# Getting started

## Build

intact is one static Go binary. The dashboard is embedded in it, and the store is
SQLite through a pure-Go driver, so no C toolchain is needed. The store can also
be PostgreSQL (see [PostgreSQL](#postgresql)).

```bash
CGO_ENABLED=0 go build -o intact ./cmd/intact

# for a Linux server from another OS
GOOS=linux GOARCH=amd64 CGO_ENABLED=0 go build -ldflags="-s -w" -o intact-linux ./cmd/intact
```

## Flags

| Flag | Default | Meaning |
| --- | --- | --- |
| `-addr` | `127.0.0.1:20130` | Listen address. |
| `-db` | `intact.db` | SQLite file, or a `postgres://user@host:5432/db` DSN. The tables are created on first start and migrated on later starts. For PostgreSQL, put the password in `PGPASSWORD`, not in the DSN: the DSN shows in `ps`. |
| `-show-totp` | | Print the TOTP secret of this install and the steps to add it to an authenticator app, then exit. |
| `-enroll` | | Print a new TOTP secret and its `otpauth://` URI for `INTACT_TOTP_SECRET`, then exit. |
| `-insecure-no-auth` | | Start with no sign-in gate. Every caller then reaches every stored credential. |

intact always starts with a sign-in gate. When `INTACT_TOTP_SECRET` is not
set, intact uses the secret that it made on the first start of this install.
A loopback bind does not protect the server, because the reference deployment
sends tunnel traffic to that same loopback port. If you accept an ungated
server, pass `-insecure-no-auth` or set `INTACT_INSECURE_NO_AUTH=1`. With no
gate, intact answers a loopback `Host` header only.

## Environment

| Variable | Meaning |
| --- | --- |
| `INTACT_TOTP_SECRET` | Base32 TOTP secret for the dashboard sign-in. Optional: when it is empty, intact uses the secret of this install, which it keeps in its database. |
| `INTACT_INSECURE_NO_AUTH` | Set it to `1` to start with no sign-in gate. It does the same as `-insecure-no-auth`. |
| `INTACT_API_TOKEN` | The master token. A machine sends it to `/v1`, `/api` and `/mcp`, and it reaches every route. A key made in the dashboard reaches less: see [Security](security.md#what-a-dashboard-key-cannot-do). Optional. |
| `INTACT_SESSION_KEY` | Key that signs the session cookie. When empty, a random key is made at start, so a restart ends every session. |
| `INTACT_SESSION_TTL` | Session lifetime in seconds (default 43200). |
| `INTACT_OWNER_LOOPBACK` | `1` gives a loopback sign-in with no forwarding header an unlimited budget. Off by default. Read `docs/security.md` before you set it. |
| `INTACT_ARENA_URL` | A mirror of the Hugging Face datasets server `/rows` API for the LMArena rankings (default `https://datasets-server.huggingface.co`). |
| `INTACT_ANTIGRAVITY_CLIENT_SECRET` | The Google OAuth client secret of the Antigravity app. Optional: intact finds the secret by itself on the first Antigravity sign-in. Set it only when that lookup fails. See [The Antigravity client secret](providers.md#the-antigravity-client-secret). |
| `INTACT_SEARCH_PROVIDER` | Which web search intact calls when a client declares Anthropic's hosted search tool: `searxng` (self-hosted, no key), or one of `brave`, `tavily`, `serper`, `exa`. Optional; with none set, web search is off. |
| `INTACT_SEARCH_KEY` | The API key of that search service. Needed for every provider except `searxng`. |
| `INTACT_SEARCH_COUNT` | How many results one search asks for, 1 to 20. Optional (default 5). |
| `INTACT_SEARCH_URL` | A base URL for that service, when it self-hosts. Optional; for `searxng` the default is `http://127.0.0.1:8888`, and the instance must allow the `json` format (`search.formats` in its `settings.yml`). |

### Enroll the sign-in

On its first start, intact makes a new TOTP secret for this install. It keeps
the secret in its database and prints it once, with these steps:

1. In an authenticator app (Google Authenticator, 1Password, Aegis), add an account.
2. Choose "Enter a setup key".
3. Type the name `intact` and the printed setup key. Keep "Time based".
4. Open the dashboard and type the six-digit code that the app shows.

To print the key again, run `intact -db <file> -show-totp`. With systemd, the
first print is also in `journalctl -u intact`.

CAUTION: Keep the database file private. It holds the TOTP secret and every
account credential.

To use your own secret instead, run `intact -enroll` and put the printed
`INTACT_TOTP_SECRET=…` line in the environment file. The environment secret
takes priority over the secret in the database.

## First account and first call

1. Open the dashboard and sign in with the six-digit code.
2. **Providers → Add**: pick a provider from the list.
   - For an API-key provider, paste the key.
   - For a coding-tool sign-in, follow the sign-in steps. See
     [Providers](providers.md#sign-in-flows).
   - The first Antigravity sign-in of an install can take one minute, because
     intact gets the client secret of the Antigravity app one time. See
     [The Antigravity client secret](providers.md#the-antigravity-client-secret).
3. **Endpoint → API keys → Create**: copy the `sk-intact-…` key. It is shown
   again only when you press Reveal.
4. Call it:

```bash
# OpenAI shape
curl https://intact.example/v1/chat/completions \
  -H "Authorization: Bearer $INTACT_KEY" -H "Content-Type: application/json" \
  -d '{"model":"groq/llama-3.3-70b-versatile","messages":[{"role":"user","content":"hi"}]}'

# Anthropic shape: any model, including non-Anthropic ones
curl https://intact.example/v1/messages \
  -H "x-api-key: $INTACT_KEY" -H "anthropic-version: 2023-06-01" -H "Content-Type: application/json" \
  -d '{"model":"codex/gpt-5.5","max_tokens":200,"messages":[{"role":"user","content":"hi"}]}'
```

Set a client's base URL as follows:
- OpenAI SDKs and tools: `https://intact.example/v1`
- Anthropic SDKs and Claude Code: `https://intact.example`

If an Anthropic client gets `https://intact.example/v1`, it sends
`/v1/v1/messages`. intact removes a repeated leading `/v1` before it routes a request, so both base URLs work.

## Deployment

The reference deployment runs intact under systemd on loopback, and exposes it
through a Cloudflare Tunnel. The TOTP sign-in guards the dashboard, and API keys
guard everything else.

`/etc/systemd/system/intact.service`:

```ini
[Unit]
Description=intact usage proxy
After=network.target

[Service]
UMask=0077
EnvironmentFile=/opt/intact/intact.env
ExecStart=/opt/intact/intact -db /opt/intact/intact.db -addr 127.0.0.1:20142
Restart=on-failure
WorkingDirectory=/opt/intact

[Install]
WantedBy=multi-user.target
```

`/opt/intact/intact.env` (mode 600) holds `INTACT_TOTP_SECRET`, and optionally
`INTACT_API_TOKEN` and `INTACT_SESSION_KEY`.

Cloudflare Tunnel ingress:

```yaml
ingress:
  - hostname: intact.example
    service: http://127.0.0.1:20142
```

### Upgrading

1. Back up the database with SQLite's backup API, not a file copy. A copy can
   miss what is still in the write-ahead log. Create a mode 700 backup directory
   and run the backup under umask 077:

   ```bash
   install -d -m 0700 /opt/intact/backup
   (umask 077 && sqlite3 /opt/intact/intact.db ".backup /opt/intact/backup/intact-$(date +%F-%H%M).db")
   ```

2. Keep the old binary for a rollback (`intact.prev`), install the new one, and
   restart: `systemctl restart intact`.

Schema changes are applied at start and are additive.

### PostgreSQL

Use PostgreSQL when intact runs on one host and its data must stay on another,
or when you want `pg_dump` backups. intact uses the same schema and the same
queries on both stores.

1. Create a role and a database that the role owns:

   ```bash
   sudo -u postgres createuser -P intact
   sudo -u postgres createdb -O intact intact
   ```

2. Add `PGPASSWORD=<password>` to `intact.env`, and start intact with the DSN:

   ```ini
   ExecStart=/opt/intact/intact -db postgres://intact@127.0.0.1:5432/intact?sslmode=disable -addr 127.0.0.1:20142
   ```

   Use `sslmode=disable` only on loopback or inside a private tunnel.

3. To move an existing SQLite install, stop intact, copy its database with the
   SQLite backup API (see [Upgrading](#upgrading)), and run `migrate-db` on the
   copy. It copies every table in one transaction and checks each row count:

   ```bash
   PGPASSWORD=<password> intact migrate-db -from /opt/intact/backup/intact-copy.db \
     -to postgres://intact@127.0.0.1:5432/intact?sslmode=disable
   ```

   `migrate-db` refuses a target that already holds connections, API keys or
   usage. `-force` replaces that data.

Back up with `pg_dump -Fc intact` and restore with
`pg_restore --clean --if-exists -d intact <file>`.

## Background work

After start, intact runs these jobs on its own:
- It fetches each provider's model list every hour and deletes models the
  provider dropped. See [Models](models.md#fetching-the-list).
- It re-tests providers that have Auto test on, every 6 hours.
- It reads the LMArena rankings once a day.
- It refreshes OAuth tokens shortly before they expire.
- It flushes drift observations to the database every 30 seconds.
