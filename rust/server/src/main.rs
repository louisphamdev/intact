//! intact serves provider credentials and forwards requests unchanged.

mod httpapi;

use std::collections::HashMap;
use std::process::ExitCode;

use intact_core::log;
use intact_core::util::quote;
use intact_parts::auth;
use intact_store::Store;

const USAGE: &str = "Usage of intact:
  -addr string
    \tlisten address (default \"127.0.0.1:20130\")
  -db string
    \tSQLite database file, or a postgres:// DSN (password from PGPASSWORD) (default \"intact.db\")
  -enroll
    \tprint a new TOTP secret and otpauth URI, then exit
  -insecure-no-auth
    \tstart with no sign-in gate; every caller reaches every stored credential
  -show-totp
    \tprint this install's TOTP secret and how to add it to an authenticator app, then exit
";

/// The flags as Go's `flag` package reads them: `-x`, `--x`, `-x=v` and `-x v`. The first argument that is no flag
/// ends them.
struct Flags(HashMap<&'static str, String>);

impl Flags {
    fn parse(args: impl IntoIterator<Item = String>, texts: &[&'static str], switches: &[&'static str]) -> Result<Self, String> {
        let mut found = HashMap::new();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let Some(flag) = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-')).filter(|f| !f.is_empty()) else { break };
            let (name, value) = flag.split_once('=').map_or((flag, None), |(name, value)| (name, Some(value.to_owned())));
            if let Some(name) = switches.iter().find(|n| **n == name) {
                let value = value.unwrap_or_else(|| "true".into());
                if !matches!(value.as_str(), "1" | "t" | "T" | "true" | "TRUE" | "True" | "0" | "f" | "F" | "false" | "FALSE" | "False") {
                    return Err(format!("invalid boolean value {} for -{name}: parse error", quote(&value)));
                }
                found.insert(*name, value);
            } else if let Some(name) = texts.iter().find(|n| **n == name) {
                let value = value.or_else(|| args.next()).ok_or_else(|| format!("flag needs an argument: -{name}"))?;
                found.insert(*name, value);
            } else {
                return Err(format!("flag provided but not defined: -{name}"));
            }
        }
        Ok(Self(found))
    }

    fn text(&self, name: &str, default: &str) -> String {
        self.0.get(name).map_or(default, String::as_str).to_owned()
    }

    fn on(&self, name: &str) -> bool {
        self.0.get(name).is_some_and(|v| matches!(v.as_str(), "1" | "t" | "T" | "true" | "TRUE" | "True"))
    }
}

fn contract_reset(args: impl IntoIterator<Item = String>) -> Result<(), String> {
    let flags = Flags::parse(args, &["db", "key", "reducer"], &[])?;
    let key = flags.text("key", "");
    let reducer = flags.text("reducer", "0");
    let reducer: i64 = reducer.parse().map_err(|_| format!("invalid value {} for flag -reducer: parse error", quote(&reducer)))?;
    if !key.is_empty() && reducer > 0 {
        return Err("cannot specify both --key and --reducer".into());
    }
    if key.is_empty() && reducer <= 0 {
        return Err("must specify either --key or --reducer".into());
    }
    let mut db = intact_store::Db::open_store(&flags.text("db", "intact.db")).map_err(|e| format!("open store: {e}"))?;
    db.reset_contract(&key, reducer).map_err(|e| format!("contract-reset: {e}"))?;
    println!("contract-reset complete (key={} reducer={reducer})", quote(&key));
    Ok(())
}

fn migrate(args: impl IntoIterator<Item = String>) -> Result<(), String> {
    let flags = Flags::parse(args, &["from", "to"], &["force"])?;
    intact_store::migrate_db(&flags.text("from", ""), &flags.text("to", ""), flags.on("force"))
}

const TOTP_SETTING: &str = "totp_secret";

/// The sign-in secret: of the environment, else the one that this install created on its first start, else a new one
/// that is saved. True means that it is new.
async fn totp_secret(store: &Store, from_env: String) -> Result<(String, bool), String> {
    if !from_env.is_empty() {
        return Ok((from_env, false));
    }
    let saved = store.run(|db| db.get_setting(TOTP_SETTING)).await.unwrap_or_default();
    if !saved.is_empty() {
        return Ok((saved, false));
    }
    let secret = auth::generate_totp_secret();
    let new = secret.clone();
    store.run(move |db| db.set_setting(TOTP_SETTING, &new)).await.map_err(|e| format!("save the TOTP secret: {e}"))?;
    Ok((secret, true))
}

/// Tells the owner how to add the secret to an authenticator app.
fn enrollment_guide(secret: &str) -> String {
    format!(
        "Dashboard sign-in: add this install's TOTP secret to an authenticator app.
  Setup key: {secret}
  Or open this URI on the phone: otpauth://totp/intact?secret={secret}&issuer=intact
  1. In the authenticator app (Google Authenticator, 1Password, Aegis), add an account.
  2. Choose \"Enter a setup key\". Type the name intact and the setup key above. Keep \"Time based\".
  3. Open the dashboard and type the 6-digit code that the app shows.
Run `intact -db <file> -show-totp` to print this again. Keep the key secret.
"
    )
}

/// The servers of a test in the place of the providers: a JSON object from a provider id to a base URL.
fn base_override() -> Result<HashMap<String, String>, String> {
    match std::env::var("INTACT_TEST_BASE_URLS") {
        Ok(text) => intact_core::gojson::parse_as(text.as_bytes()).map_err(|e| format!("INTACT_TEST_BASE_URLS: {e}")),
        Err(_) => Ok(HashMap::new()),
    }
}

/// glibc keeps the memory that is freed, in one heap for each thread. The server is idle most of the time, on small
/// machines: it keeps one heap, and gives the free parts back.
mod heap {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    pub fn keep_one() {
        // SAFETY: it sets a number of the allocator, before any other thread starts.
        unsafe { libc::mallopt(libc::M_ARENA_MAX, 1) };
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    pub async fn trim_loop() {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(20)).await;
            // SAFETY: it takes the lock of the allocator, and touches free memory only.
            unsafe { libc::malloc_trim(0) };
        }
    }

    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    pub fn keep_one() {}

    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    pub async fn trim_loop() {}
}

/// Listens. An address without a host is every address of the machine, as in Go.
async fn listen(address: &str) -> std::io::Result<tokio::net::TcpListener> {
    if !address.starts_with(':') {
        return tokio::net::TcpListener::bind(address).await;
    }
    match tokio::net::TcpListener::bind(format!("[::]{address}")).await {
        Err(e) if e.kind() != std::io::ErrorKind::AddrInUse => tokio::net::TcpListener::bind(format!("0.0.0.0{address}")).await,
        bound => bound,
    }
}

async fn run(flags: Flags) -> Result<(), String> {
    let store = Store::open(&flags.text("db", "intact.db")).map_err(|e| format!("open store: {e}"))?;
    let env = |name: &str| std::env::var(name).unwrap_or_default();
    let no_auth = flags.on("insecure-no-auth") || env("INTACT_INSECURE_NO_AUTH") == "1";
    let from_env = env("INTACT_TOTP_SECRET");
    let mut config = None;
    if !no_auth || !from_env.is_empty() || flags.on("show-totp") {
        let (secret, fresh) = totp_secret(&store, from_env).await?;
        if flags.on("show-totp") {
            print!("{}", enrollment_guide(&secret));
            return Ok(());
        }
        config = Some(auth::from_secret(&secret)?);
        if fresh {
            log!("\n{}", enrollment_guide(&secret));
        }
    }
    if config.is_none() {
        log!("WARNING: no INTACT_TOTP_SECRET set, the server is not authenticated");
    }
    let address = flags.text("addr", "127.0.0.1:20130");
    let api = httpapi::Api::start(store, base_override()?, config).await;
    let listener = listen(&address).await.map_err(|e| format!("listen tcp {address}: {e}"))?;
    tokio::spawn(heap::trim_loop());
    log!("intact listening on http://{address}");
    api.serve(listener).await;
    Ok(())
}

fn main() -> ExitCode {
    heap::keep_one();
    let mut args = std::env::args().skip(1).peekable();
    let command = args.next_if(|a| a == "migrate-db" || a == "contract-reset");
    let ended = match command.as_deref() {
        Some("migrate-db") => migrate(args).map_err(|e| format!("migrate-db: {e}")),
        Some(_) => contract_reset(args).map_err(|e| format!("contract-reset: {e}")),
        None => match Flags::parse(args, &["addr", "db"], &["enroll", "show-totp", "insecure-no-auth"]) {
            Err(err) => {
                eprint!("{err}\n{USAGE}");
                return ExitCode::from(2);
            }
            Ok(flags) if flags.on("enroll") => {
                let secret = auth::generate_totp_secret();
                println!(
                    "INTACT_TOTP_SECRET={secret}\nAdd this to your authenticator app:\n  otpauth://totp/intact?secret={secret}&issuer=intact"
                );
                Ok(())
            }
            Ok(flags) => {
                let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
                runtime.map_err(|e| e.to_string()).and_then(|runtime| runtime.block_on(run(flags)))
            }
        },
    };
    match ended {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            log!("{err}");
            ExitCode::FAILURE
        }
    }
}
