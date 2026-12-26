//! Finds a part on boodmo.com and reads its compatibility list.

use super::browser::run_script;
use super::{CompatRow, PartMeta, Scrape, SelectedBy};
use crate::config::BrowserConfig;
use crate::error::{ErrorCode, ScrapeError, WithCode};
use regex::Regex;
use scraper::{Html, Selector};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::Path;
use tracing::{info, warn};
use url::Url;

const BASE: &str = "https://boodmo.com";

/// What the search led to.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SearchOutcome {
    Found {
        url: String,
        selected_by: SelectedBy,
    },
    /// No page was found. count is the number of results that the page itself states, or None when it states none: then
    /// it is not proven that the search worked.
    NotFound { count: Option<usize> },
}

/// Searches the part and reads its page, each in a new browser. Nothing is cached.
pub async fn scrape(
    part_number: &str,
    browser: &BrowserConfig,
    profiles: &Path,
) -> Result<Scrape, ScrapeError> {
    match search_part(part_number, browser, profiles).await? {
        SearchOutcome::Found { url, selected_by } => {
            let (rows, meta) = fetch_part_page(&url, part_number, browser, profiles).await?;
            Ok(Scrape::Page {
                url,
                selected_by,
                rows,
                meta,
            })
        }
        SearchOutcome::NotFound { count: Some(count) } => {
            info!(count, "Boodmo has no catalog part for this number");
            Ok(Scrape::PartNotFound)
        }
        SearchOutcome::NotFound { count: None } => {
            warn!("Boodmo search page returned no result count; treating as failed scrape rather than part not found");
            Err(ScrapeError::new(
                ErrorCode::ScrapeFailed,
                "Boodmo search page did not finish rendering results",
            ))
        }
    }
}

/// The letters and digits of a part number, in capitals.
fn normalize_part_number(pn: &str) -> String {
    pn.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_uppercase()
}

// ---------------------------------------------------------------------------
// Candidate selection
// ---------------------------------------------------------------------------

fn contains_part_number(haystack: &str, key: &str) -> bool {
    if key.is_empty() {
        return false;
    }

    let normalized_key = normalize_part_number(key);
    if normalize_part_number(haystack).contains(&normalized_key) {
        return true;
    }

    let ellipsis_re = Regex::new(r"\.\.\.|…").unwrap();
    haystack.split_whitespace().any(|token| {
        let pieces: Vec<_> = ellipsis_re.split(token).collect();
        if pieces.len() != 2 {
            return false;
        }

        let prefix = normalize_part_number(pieces[0]);
        let suffix = normalize_part_number(pieces[1]);
        prefix.len() >= 2
            && suffix.len() >= 2
            && prefix.len() + suffix.len() <= normalized_key.len()
            && normalized_key.starts_with(&prefix)
            && normalized_key.ends_with(&suffix)
    })
}

fn pick_candidate(links: &[(String, String)], pn: &str) -> Vec<String> {
    let key = normalize_part_number(pn);
    let mut seen = HashSet::new();
    let mut scored = Vec::new();

    for (href, text) in links {
        let parsed =
            Url::parse(href).or_else(|_| Url::parse(BASE).and_then(|base| base.join(href)));
        if let Ok(parsed) = parsed {
            let path = parsed.path().to_string();
            let url = parsed.to_string();

            if seen.contains(&url) || !path.contains("/catalog/part-") {
                continue;
            }
            seen.insert(url.clone());

            if key.is_empty() {
                continue;
            }

            let score = if contains_part_number(text, &key) {
                2
            } else if contains_part_number(&path, &key) {
                1
            } else {
                continue;
            };

            scored.push((score, url));
        }
    }

    scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    scored.into_iter().map(|(_, url)| url).collect()
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct SearchResultLink {
    href: String,
    text: String,
}

#[derive(Deserialize)]
struct SearchResultPage {
    heading: String,
    links: Vec<SearchResultLink>,
    current_url: String,
}

/// Searches Boodmo for the part. It opens boodmo.com/search/, so use it only where that is permitted.
async fn search_part(
    pn: &str,
    browser: &BrowserConfig,
    profiles: &Path,
) -> Result<SearchOutcome, ScrapeError> {
    info!("searching Boodmo");
    let mut search_url =
        Url::parse(BASE).code(ErrorCode::ScrapeFailed, "Invalid Boodmo base URL")?;
    search_url
        .path_segments_mut()
        .map_err(|()| {
            ScrapeError::new(
                ErrorCode::ScrapeFailed,
                "Boodmo base URL cannot accept a search path",
            )
        })?
        .push("search")
        .push(pn)
        .push("");
    let search_url = search_url.to_string();
    let part_number_json =
        serde_json::to_string(pn).code(ErrorCode::ScrapeFailed, "Failed to encode part number")?;
    let script = format!(
        r#"(async () => {{
            const input = document.querySelector('input[formcontrolname="term"]');
            if (!input || !input.form) return JSON.stringify({{
                heading: '',
                current_url: location.href,
                links: []
            }});
            const setValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set;
            setValue.call(input, {part_number_json});
            input.dispatchEvent(new Event('input', {{ bubbles: true }}));
            input.dispatchEvent(new Event('change', {{ bubbles: true }}));
            input.form.requestSubmit();
            for (let i = 0; i < 100; i++) {{
                if (location.pathname.includes('/catalog/part-')
                    || document.querySelectorAll('a[href*="/catalog/part-"]').length > 0) {{
                    await new Promise(resolve => setTimeout(resolve, 800));
                    break;
                }}
                await new Promise(resolve => setTimeout(resolve, 200));
            }}
            return JSON.stringify({{
                heading: document.querySelector('h1.h1-search')?.innerText.trim()
                    || document.querySelector('h1')?.innerText.trim()
                    || '',
                current_url: location.href,
                links: Array.from(document.querySelectorAll('a[href*="/catalog/part-"]'))
                    .map(a => ({{ href: a.href, text: (a.innerText || a.textContent || '').trim() }}))
            }});
        }})()"#
    );

    let links_json = run_script(
        &search_url,
        "document.querySelector('input[formcontrolname=\"term\"]')",
        &script,
        browser,
        profiles,
    )
    .await?;
    let page: SearchResultPage = serde_json::from_str(&links_json).code(
        ErrorCode::ScrapeFailed,
        "Failed to parse Boodmo search results",
    )?;
    let links_count = page.links.len();
    let heading_debug = page.heading.clone();
    let url_debug = page.current_url.clone();
    let outcome = choose_result(page, pn);
    if matches!(outcome, SearchOutcome::NotFound { .. }) {
        info!(heading = heading_debug, links_count, current_url = url_debug, "Boodmo search yielded no matching part");
    }
    Ok(outcome)
}

fn choose_result(page: SearchResultPage, pn: &str) -> SearchOutcome {
    let SearchResultPage {
        heading,
        links,
        current_url,
    } = page;
    if Url::parse(&current_url)
        .map(|url| url.path().contains("/catalog/part-"))
        .unwrap_or(false)
    {
        info!(url = current_url, "Boodmo opened the matching catalog part");
        return SearchOutcome::Found {
            url: current_url,
            selected_by: SelectedBy::Redirect,
        };
    }

    let link_pairs: Vec<(String, String)> = links
        .iter()
        .map(|link| (link.href.clone(), link.text.clone()))
        .collect();

    let candidates = pick_candidate(&link_pairs, pn);
    if let Some(first) = candidates.first() {
        info!(url = first, "found a matching part");
        return SearchOutcome::Found {
            url: first.clone(),
            selected_by: SelectedBy::SearchMatch,
        };
    }

    let result_count = Regex::new(r"(?i)^\s*(\d+)\s+results?\s+found")
        .unwrap()
        .captures(&heading)
        .and_then(|captures| captures.get(1))
        .and_then(|count| count.as_str().parse::<usize>().ok());
    if result_count.unwrap_or(0) > 0
        && let Some(first) = links.first()
    {
        info!(
            url = first.href,
            "no result shows the number, so Boodmo's top search result is used"
        );
        return SearchOutcome::Found {
            url: first.href.clone(),
            selected_by: SelectedBy::TopResult,
        };
    }

    SearchOutcome::NotFound {
        count: result_count,
    }
}

#[derive(Deserialize)]
struct RenderedMake {
    label: String,
    html: String,
    #[serde(default)]
    incomplete: bool,
}

#[derive(Deserialize)]
struct RenderedPage {
    section_found: bool,
    makes: Vec<RenderedMake>,
    #[serde(default)]
    breadcrumbs: Vec<String>,
    #[serde(default)]
    product_title: Option<String>,
    #[serde(default)]
    brand_name: Option<String>,
}

/// Opens a catalog part page and reads its category breadcrumb metadata and compatibility list.
async fn fetch_part_page(
    url: &str,
    part_number: &str,
    browser: &BrowserConfig,
    profiles: &Path,
) -> Result<(Vec<CompatRow>, Option<PartMeta>), ScrapeError> {
    info!(url, "reading the part metadata and compatibility list");
    let script = r#"(async () => {
        const clean = value => (value || '').replace(/\s+/g, ' ').trim();
        const readMeta = () => {
            const breadcrumbs = Array.from(document.querySelectorAll('ul.breadcrumbs a[href^="/catalog/"]'))
                .filter(a => {
                    try {
                        const path = new URL(a.href, location.origin).pathname.replace(/\/+$/, '');
                        return path !== '/catalog' && !path.startsWith('/catalog/part-');
                    } catch (_) {
                        return false;
                    }
                })
                .map(a => clean(a.innerText || a.textContent))
                .filter(Boolean);
            const titleEl = document.querySelector('h2.part-info__name, .part-info h2, main h2, h1');
            const brandEl = document.querySelector('.part-info__brand a, .part-info__brand, [class*="part-info"] a[href*="/brands/"], a[href*="/brands/"]');
            return {
                breadcrumbs,
                product_title: clean(titleEl?.innerText || titleEl?.textContent) || null,
                brand_name: clean(brandEl?.innerText || brandEl?.textContent) || null
            };
        };
        const result = (sectionFound, makes) => JSON.stringify({
            section_found: sectionFound,
            makes,
            ...readMeta()
        });
        const viewCompatibility = Array.from(document.querySelectorAll('a, button, [role="button"]'))
            .find(element => /^view compatibility$/i.test((element.innerText || element.textContent || '').trim()));
        if (viewCompatibility) viewCompatibility.click();
        for (let i = 0; i < 100 && !document.querySelector('#compatibility .compatibility-list__item'); i++) {
            await new Promise(resolve => setTimeout(resolve, 300));
        }
        const section = document.querySelector('#compatibility');
        if (!section) return result(false, []);
        const tabs = Array.from(section.querySelectorAll('.compatibility-nav__list__item'));
        const results = [];
        for (const tab of tabs) {
            tab.click();
            await new Promise(resolve => setTimeout(resolve, 150));
            for (let i = 0; i < 50; i++) {
                const more = Array.from(section.querySelectorAll('.btn'))
                    .find(element => /^view more\s*\(\d+\)$/i.test((element.innerText || '').trim()));
                if (!more) break;
                more.click();
                await new Promise(resolve => setTimeout(resolve, 150));
            }
            const remaining = Array.from(section.querySelectorAll('.btn'))
                .some(element => /^view more\s*\(\d+\)$/i.test((element.innerText || '').trim()));
            results.push({
                label: (tab.innerText || tab.textContent || '').trim(),
                html: section.querySelector('.compatibility-list')?.outerHTML || '',
                incomplete: remaining
            });
        }
        return result(true, results);
    })()"#;
    let page_json = run_script(
        url,
        "location.pathname.includes('/catalog/part-') && document.readyState === 'complete'",
        script,
        browser,
        profiles,
    )
    .await?;
    let page: RenderedPage = serde_json::from_str(&page_json).code(
        ErrorCode::ScrapeFailed,
        "Failed to parse rendered compatibility data",
    )?;
    if !page.section_found {
        warn!(url, "the part page has no compatibility section");
    }
    let meta = extract_part_meta(&page);
    let rows = parse_part_page(page, url, part_number)?;
    Ok((rows, meta))
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|s| !s.is_empty())
}

fn extract_part_meta(page: &RenderedPage) -> Option<PartMeta> {
    let crumbs: Vec<String> = page
        .breadcrumbs
        .iter()
        .filter_map(|c| non_empty(Some(c)))
        .collect();
    let meta = PartMeta {
        category: crumbs.first().cloned(),
        subcategory: crumbs.get(1).cloned(),
        part_type: crumbs.get(2).cloned(),
        brand: non_empty(page.brand_name.as_deref()),
        name: non_empty(page.product_title.as_deref()),
    };
    if meta.category.is_none()
        && meta.subcategory.is_none()
        && meta.part_type.is_none()
        && meta.brand.is_none()
        && meta.name.is_none()
    {
        None
    } else {
        Some(meta)
    }
}

fn parse_part_page(
    page: RenderedPage,
    url: &str,
    part_number: &str,
) -> Result<Vec<CompatRow>, ScrapeError> {
    let mut rows = Vec::new();
    let item_selector = Selector::parse(".compatibility-list__item").unwrap();
    let expected_count_re = Regex::new(r"\((\d+)\)").unwrap();

    for make in page.makes {
        let document = Html::parse_fragment(&make.html);
        let actual_count = document.select(&item_selector).count();
        let expected_count = expected_count_re
            .captures(&make.label)
            .and_then(|captures| captures.get(1))
            .and_then(|count| count.as_str().parse::<usize>().ok());
        if make.incomplete
            || expected_count
                .map(|count| count != actual_count)
                .unwrap_or(false)
        {
            return Err(ScrapeError::new(
                ErrorCode::IncompleteResult,
                format!(
                    "Boodmo compatibility list for {} was only partially rendered ({} of {}).",
                    make.label,
                    actual_count,
                    expected_count
                        .map(|count| count.to_string())
                        .unwrap_or_else(|| "unknown".to_string())
                ),
            ));
        }
        for item in document.select(&item_selector) {
            let value = |name: &str| {
                let selector = Selector::parse(&format!("[data-head-title=\"{name}\"]")).unwrap();
                item.select(&selector)
                    .next()
                    .map(|element| element.text().collect::<String>().trim().to_string())
                    .unwrap_or_default()
            };
            rows.push(CompatRow {
                part_number: part_number.to_string(),
                maker: make
                    .label
                    .split('(')
                    .next()
                    .unwrap_or(&make.label)
                    .trim()
                    .to_string(),
                model: value("Model"),
                year: value("Year"),
                engine: value("Engine"),
                power_hp: value("Power (hp)"),
                fuel: value("Fuel type"),
                engine_code: value("Engine type"),
                source_url: url.to_string(),
            });
        }
    }

    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_number_matching_ignores_separators() {
        assert!(contains_part_number("OEM part 6Q0 411 314 P", "6Q0411314P"));
    }

    #[test]
    fn part_number_matching_supports_boodmo_truncated_numbers() {
        assert!(contains_part_number("FILTER 263...752", "2630002752"));
        assert!(!contains_part_number("FILTER 263...752", "2630002762"));
        assert!(contains_part_number("6Q...14P", "6Q0411314P"));
    }

    #[test]
    fn candidate_selection_accepts_relative_catalog_links() {
        let links = vec![(
            "/catalog/part-stabiliser_mounting-4943222/".to_string(),
            "6Q0411314P".to_string(),
        )];
        assert_eq!(
            pick_candidate(&links, "6Q0411314P"),
            vec!["https://boodmo.com/catalog/part-stabiliser_mounting-4943222/"]
        );
    }

    fn page(label: &str, incomplete: bool) -> RenderedPage {
        RenderedPage {
            section_found: true,
            makes: vec![RenderedMake {
                label: label.into(),
                html: r#"<div class="compatibility-list"><div class="compatibility-list__item">
                    <span data-head-title="Model"> SWIFT 3RD GEN 1.3L VDI MT </span>
                    <span data-head-title="Year">01.2018 - 02.2020</span>
                    <span data-head-title="Engine">1.3 L</span>
                    <span data-head-title="Power (hp)">74 h.p.</span>
                    <span data-head-title="Fuel type">Diesel</span>
                    <span data-head-title="Engine type">D13A</span></div></div>"#
                    .into(),
                incomplete,
            }],
            breadcrumbs: vec![
                "Suspension and Arms".into(),
                "Stabilizer Components".into(),
                "Stabilizer Bush".into(),
            ],
            product_title: Some("  RUBBER   BUSH  ".into()),
            brand_name: Some("VAG (VW, AUDI, SKODA)".into()),
        }
    }

    #[test]
    fn part_meta_extracts_three_level_breadcrumb_brand_and_name() {
        let meta = extract_part_meta(&page("MARUTI SUZUKI (1)", false)).unwrap();
        assert_eq!(
            meta,
            PartMeta {
                category: Some("Suspension and Arms".into()),
                subcategory: Some("Stabilizer Components".into()),
                part_type: Some("Stabilizer Bush".into()),
                brand: Some("VAG (VW, AUDI, SKODA)".into()),
                name: Some("RUBBER BUSH".into()),
            }
        );

        let empty = RenderedPage {
            section_found: false,
            makes: vec![],
            breadcrumbs: vec![],
            product_title: Some("   ".into()),
            brand_name: None,
        };
        assert_eq!(extract_part_meta(&empty), None);
    }

    #[test]
    fn rows_are_read_and_a_partly_rendered_list_is_refused() {
        let url = "https://boodmo.com/catalog/part-pump-1/";
        let rows = parse_part_page(page("MARUTI SUZUKI (1)", false), url, "17400M86J31").unwrap();
        assert_eq!(
            rows,
            vec![CompatRow {
                part_number: "17400M86J31".into(),
                maker: "MARUTI SUZUKI".into(),
                model: "SWIFT 3RD GEN 1.3L VDI MT".into(),
                year: "01.2018 - 02.2020".into(),
                engine: "1.3 L".into(),
                power_hp: "74 h.p.".into(),
                fuel: "Diesel".into(),
                engine_code: "D13A".into(),
                source_url: url.into(),
            }]
        );
        for bad in [
            page("MARUTI SUZUKI (2)", false),
            page("MARUTI SUZUKI (1)", true),
        ] {
            let error = parse_part_page(bad, url, "17400M86J31").unwrap_err();
            assert_eq!(error.code, ErrorCode::IncompleteResult);
        }
    }

    fn search(heading: &str, current_url: &str, link: Option<(&str, &str)>) -> SearchOutcome {
        let links = link.into_iter().map(|(href, text)| SearchResultLink {
            href: href.into(),
            text: text.into(),
        });
        choose_result(
            SearchResultPage {
                heading: heading.into(),
                links: links.collect(),
                current_url: current_url.into(),
            },
            "6Q0411314P",
        )
    }

    #[test]
    fn the_search_result_says_how_the_page_was_chosen() {
        let here = "https://boodmo.com/search/6Q0411314P/";
        let part = "https://boodmo.com/catalog/part-x-1/";
        let found = |selected_by| SearchOutcome::Found {
            url: part.into(),
            selected_by,
        };
        assert_eq!(search("", part, None), found(SelectedBy::Redirect));
        assert_eq!(
            search("2 results found", here, Some((part, "6Q0 411 314 P"))),
            found(SelectedBy::SearchMatch)
        );
        assert_eq!(
            search("2 results found", here, Some((part, "other"))),
            found(SelectedBy::TopResult)
        );
        assert_eq!(
            search("0 results found", here, None),
            SearchOutcome::NotFound { count: Some(0) }
        );
        assert_eq!(
            search("", here, None),
            SearchOutcome::NotFound { count: None }
        );
    }
}
