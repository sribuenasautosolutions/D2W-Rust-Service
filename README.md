# D2W Boodmo Rust Service

Reads the vehicle compatibility of a part from boodmo.com and sends it to the D2W Java backend. It has an HTTP API, a
bounded queue in memory, and a browser per scrape. It has no database: Java does all matching and saving.

## Run it

1. Install Rust (stable) and Google Chrome or Microsoft Edge.
2. Copy `.env.example` to `.env` and replace both secrets. Java needs the same two values. One way to make one, in PowerShell:

   ```powershell
   -join ((1..48) | ForEach-Object { '{0:x}' -f (Get-Random -Maximum 16) })
   ```

   For production, use the generator of your secret store instead.
3. Start it in this folder:

   ```powershell
   cargo run --release
   ```

4. Check it: <http://127.0.0.1:8090/api/v1/health>

Stop it with Ctrl+C. A browser window opens during each scrape, because Boodmo does not render for a headless browser.

All settings, with their defaults, are explained in `.env.example`. The service does not start with a missing, short,
equal or placeholder secret.

## API

`POST /api/v1/scrapes`, with `Authorization: Bearer <BOODMO_API_SECRET>`:

```json
{ "requestId": "42", "partNumber": "17400M86J31", "callbackUrl": "http://127.0.0.1:8080/internal/boodmo/scrape-results" }
```

| Answer | Meaning |
| --- | --- |
| 202 | `{"requestId":"42","status":"ACCEPTED"}`. The result follows as a callback. |
| 400 `INVALID_REQUEST` | Also when the host of `callbackUrl` is not in `BOODMO_CALLBACK_ALLOWED_HOSTS` |
| 401 `UNAUTHORIZED` | |
| 409 `DUPLICATE_REQUEST` | This request is already waiting, running or being delivered |
| 409 `REQUEST_ID_CONFLICT` | The id is in use for another part number |
| 429 `QUEUE_FULL` | Try again after `Retry-After` seconds |
| 503 `SERVICE_STOPPING` | |

`GET /api/v1/health` needs no secret: `status`, `activeScrapes`, `queueDepth`, `maxConcurrentScrapes`,
`availableQueueCapacity`, `pendingCallbacks`.

## Callback

`POST` to the `callbackUrl`, with `requestId`, `partNumber`, `status` (`COMPLETED`, `NO_DATA`, `PART_NOT_FOUND`, `FAILED`),
`partNotFound`, `sourceUrl`, `selectedBy`, `rows`, `errorCode` and `errorMessage`.

- `X-Boodmo-Timestamp`: Unix seconds
- `X-Boodmo-Signature`: `sha256=` + hex HMAC-SHA256 of `<timestamp>.<body>` with `BOODMO_CALLBACK_SECRET`

A connection problem, 5xx, 408, 425 or 429 is tried again with growing pauses, up to `BOODMO_CALLBACK_MAX_ATTEMPTS`. Any
other answer is final. The same result can therefore arrive twice; Java finishes a run only once.

## Limitations

- The queue is in memory. On Ctrl+C or SIGTERM the open requests are finished or reported as `SERVICE_STOPPING`. A crash loses
  them, and Java then fails their runs after its stale timeout. A lasting queue shared by several servers (for example Redis)
  is Phase 2: it would replace `src/queue.rs`, not the scraper.
- When no search result shows the part number, Boodmo's top result is used, as before (`selectedBy` is then `TOP_RESULT`).
- CAPTCHAs and blocks are not bypassed. They are reported as `BOODMO_BLOCKED`.
- Only tried on Windows so far.

## Test

```powershell
cargo test
```

The tests never contact Boodmo.
