# Port of intact to Rust

Goal: less memory on a small server. The binary keeps the flags, the environment, the database, the routes and the answers of the Go build, so it can take the place of `intact` with no other change.

The Go build stays in the repository until the owner replaces it. It is the reference: when the two builds differ, the Rust build is wrong, unless the difference is in the list at the end of this page.

## Layout

`rust/` is a Cargo workspace. A crate has the limits of the Go packages it replaces.

| Crate | Go packages |
| --- | --- |
| `core` (`intact_core`) | `upstream`, and the rules of Go's `encoding/json`, `net/http` client and `log` |
| `parts` (`intact_parts`) | `provider`, `filter`, `usage`, `auth`, `oauth`, `agsecret`, `websearch`, `servertools` |
| `store` (`intact_store`) | `store` |
| `translate` (`intact_translate`) | `translate` |
| `contract` (`intact_contract`) | `contract`, `drift` |
| `server` (binary `intact`) | `httpapi`, `web`, `cmd/intact` |
| `parity` | A program for the checks: it runs a function of the port on lines of JSON |

## Rules of the port

1. Port the behavior, not the lines. Keep every rule, limit, message text, log text, JSON key and SQL text of the Go source. Do not add a feature, and do not leave one out. If you find a bug in the Go source, keep the behavior and report it.
2. One Go file is one Rust module with the same name (`internal/store/apikey.go` → `store/src/apikey.rs`), or a few modules when the file is long. A Go function `FooBar` is `foo_bar`. A type keeps its name.
3. Keep the comments that give a reason. Drop the comments that repeat the code. Write new ones in plain English, three lines at most, and name no line number of another file.
4. JSON:
   - Read and write with `intact_core::gojson`. `marshal` writes as `json.Marshal`: keys of a `Value` object in byte order, `<`, `>` and `&` escaped, `1` for `1.0`.
   - `gojson::parse` is `json.Unmarshal` into an `any`: each number becomes a float64, so `1.0` prints as `1` after it. `gojson::parse_exact` is a decoder with `UseNumber()`: each number keeps its text. Use the one that the Go code uses. Write a float with `gojson::float(f)` and not with `json!(f)`, which prints `1.0`. Compare numbers with `as_f64` or `as_i64`: `==` compares their texts.
   - Do not use `#[serde(flatten)]` and untagged enums: they lose numbers here.
   - For a Go struct, derive `Serialize` with the fields in the order of the Go struct and the names of its tags. `omitempty` is `skip_serializing_if`. A nil slice prints `null` in Go and an empty one `[]`: keep the one that the Go code gives.
   - Go accepts a `null` for any field and keeps its zero value. Prefer to read a `Value` with `gojson::text`, `v["key"]` and `as_…`, or put `#[serde(default, deserialize_with = "gojson::null_is_zero")]` on the field.
   - `json.RawMessage` is `gojson::Raw`. It keeps the order of the keys and the format of the numbers.
   - `map[string]any` is `serde_json::Map`. Where the Go code walks a map in random order, walk it in key order.
5. Text: a Go string can hold broken UTF-8 and is cut at bytes. Cut with `util::head`, which never splits a character.
6. Concurrency: the server runs on one tokio thread.
   - A goroutine is `tokio::spawn`. Use `intact_core::util::Mutex` for shared state and never hold its guard over an `await`.
   - A stream converter of Go reads and writes in a loop. Here it is a state machine with no I/O: `push(&mut self, bytes, out: &mut Vec<u8>)` for each piece that comes and `finish(&mut self, error: Option<&str>, out: &mut Vec<u8>)` at the end. A piece can end anywhere, also inside a character.
   - Long CPU work on a large body goes to `tokio::task::spawn_blocking` only where the Go code starts a goroutine for it.
7. Outgoing calls: `intact_core::net::Call`. `net::TOTAL` is `upstream.Do`, `net::STREAM` is `upstream.DoStream`. The error text of a passed limit is `net::DEADLINE`.
8. Database: a method of the Go `Store` is a blocking method of `Db` in the `store` crate with the same name in snake case, for example `ListConnections` → `pub fn list_connections(&mut self) -> Result<Vec<Connection>>`. A caller runs it with `store.run(|db| db.list_connections()).await`, or `store.run_slow` for work that no request waits for. Keep the SQL in the SQLite dialect: `Db` rewrites it for PostgreSQL.
9. Randomness, ids and hashes: `intact_core::util` and `aws-lc-rs`. Time: `jiff` and `util::rfc3339`. Log: `intact_core::log!`, with the text of the Go line.
10. No `unwrap` on data from outside. No new dependency without a reason.

## Checks

- `cmd/parity` (Go) and `rust/parity` (Rust) run the same function on the same input. `rust/parity.sh <group> <seed> <count>` makes random inputs, runs both and compares each line. The groups are `parts`, `store`, `translate` and `contract`, each with a file in both programs. A function that Go does not export is reached through a file `parity_export.go` with the tag `parity || parity_<group>` in its package.
- `rust/acceptance/run.sh <intact binary> [regexp]` runs the Go tests of `internal/httpapi` against the Rust binary. An overlay (`rustbin.go`) makes the Go constructor of the server return a proxy to the binary, which works on the database of the test, so the Go source stays as it is. The report counts the tests that reached the binary. A test that cannot pass there is in `go-only.txt` with the reason and with the Rust test that takes its place. With `INTACT_TEST_PG_DSN` the same run works on PostgreSQL.
- Rust unit tests hold what the two cannot reach: stream pieces cut at every byte, database migrations, and limits.

## Memory

The server runs on one thread, with one more thread for each of the two database connections. glibc keeps freed memory for each thread, so `main.rs` sets one heap (`M_ARENA_MAX`) and gives the free pages back every 20 seconds (`malloc_trim`).

## Where the two builds differ on purpose

JSON and text:

- JSON nested deeper than 127 levels is refused. The limit protects the stack.
- A number with an exponent keeps its value, and its text gets the sign of the exponent: `1E5` is written `1e+5`.
- The names of JSON fields must match exactly. Go also takes `"Model"` for `"model"`.
- An array in the place of an object inside a value is read as the fields of the object, in order. Go refuses it. The outermost value is checked.
- The texts of the JSON, regex and archive decoders are their own: only the part that intact writes before them is the same.
- A text is never cut inside a character (signatures of errors, notes, test messages, tool names over 64 bytes, Telegram messages). Go cuts at a byte and sends U+FFFD.
- Three panics of Go do not happen: a tool call that is no object (`healToolPairs`), a body of `null` for a compaction (`withStream`), and a hosted web search of two rounds with a contract trace (`serverTools`).
- A gzip body with reserved flags is refused, and the error of a broken one names no offset (contract traces).
- The samples of a drift change end at a whole character.
- `const` wins over `enum` in a schema for Gemini that has both. Go takes one at random.

Network:

- A PostgreSQL DSN reaches a server without TLS, or with it off (`sslmode=disable` or `prefer`).
- The fetch tool and a webhook refuse a host when any of its addresses is private, and a host that the URL parser rewrites (`127.1`, `0x7f000001`). Go looks at the address that it dials.
- The TLS and HTTP/2 handshakes are those of rustls and hyper, so a provider that looks at them sees another client than before.
- The sign-in URL escapes `~` and `*` in another way. The decoded values are the same.

Server:

- A new account of a sign-in is stored in one transaction. Go stores it and deletes it again after a failure.
- The search for the sentence that a provider answers with 429 compiles its pattern on another thread, and gives up on a system prompt of about 400 KB. Then the model judges the error.
- Ties are broken in a fixed order where Go walks a map (switching accounts off, alerts of a burst).
- A contract capture that is dropped or fails gives its place in the queue back. In Go a dropped untrusted trace and a panic while sealing keep it until the restart.
- `since` and `limit` outside of 64 bits read as 0. A contract decision has a limit of 1 MiB.
- `store.Open(":memory:")` works.
- `INTACT_TEST_BASE_URLS` puts test servers in the place of the providers. Only the acceptance run sets it.

## Faults of the Go build that the port keeps

They were found during the port, and the two builds behave the same.

- `v1.go` calls `ObserveFrom` and never `ObserveFromKey`, so a drift change never names the API key that sent it, and the rule of the drift review "a change that a key brought needs the owner" never applies. To repair it stops the automatic blacklist for every client with a key. The owner decided on 2026-12-29 to keep it as it is.
- `Reduce` (contracts) gives a repeated delta path to the event that had it first, and `ClaimGolden` counts two tools of one version as one.

These were repaired in both builds, with a test for each:

- `createKey` ignored an error of the body: one field of a wrong type gave a key named "key" that may use every model. It answers 400 now.
- `publicIP` let the fetch tool reach IPv6 addresses that hold a private IPv4 address (`64:ff9b::/96`, `2002::/16`).
- `forceRefresh` renewed a token once more when another request had renewed it a moment before.
- The replay of an error sent no `Content-Type`, so a provider could refuse it for another reason than the first time.
- `OpenAIStreamToResponses` and `OpenAIResponseToResponses` dropped `refusal` and `reasoning_details`.
- `OpenAIToAnthropicFor`, `AnthropicToOpenAI` and `WithoutUnsignedThinking` wrote `"messages":null` when no message was left.
- The marker of a compaction always said that 0 earlier messages were kept.
- The MCP tool `drift_review` did not resume a review that is paused.
- `contractResolveFinding` answered 400 `sql: no rows in result set` for an unknown finding, not 404.
- `errorVerdicts` did not read `?limit=`.
- `updateProfile` left the provider out of the message when the name exists already.
- `profileModelsHandler` read a model list for `?refresh=1` and threw it away. It refreshes the list of the provider now.
