//! What travels with a call: who sent it, when it must end, and what the routing learned about it.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use super::models::TestRun;
use super::principal::Principal;
use intact_core::net::DEADLINE;

/// Says once that something ended: the client went away, or a job was stopped.
#[derive(Clone)]
pub struct Token(Arc<watch::Sender<bool>>);

impl Default for Token {
    fn default() -> Self {
        Self(Arc::new(watch::Sender::new(false)))
    }
}

impl Token {
    pub fn cancel(&self) {
        self.0.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }

    pub async fn cancelled(&self) {
        let _ = self.0.subscribe().wait_for(|gone| *gone).await;
    }
}

pub const CANCELED: &str = "context canceled";

/// A clone keeps the same end. The default one never ends and belongs to nobody.
#[derive(Clone, Default)]
pub struct Ctx {
    tokens: Vec<Token>,
    deadline: Option<Instant>,
    pub principal: Principal,
    /// The model id that the caller sent, before its provider prefix is removed.
    pub caller_model: String,
    /// The conversation, for the account that holds its prompt cache. "" when unknown.
    pub session_key: String,
    /// The call is a model test.
    pub test: Option<Arc<TestRun>>,
}

impl Ctx {
    /// This context, which also ends with `token`.
    pub fn with_token(mut self, token: Token) -> Self {
        self.tokens.push(token);
        self
    }

    /// This context, which also ends after `limit`.
    pub fn within(mut self, limit: Duration) -> Self {
        let end = Instant::now() + limit;
        self.deadline = Some(self.deadline.map_or(end, |d| d.min(end)));
        self
    }

    /// `context.WithoutCancel`: the same values, and no end.
    pub fn detached(&self) -> Self {
        Self { tokens: Vec::new(), deadline: None, ..self.clone() }
    }

    pub fn by(mut self, principal: Principal) -> Self {
        self.principal = principal;
        self
    }

    /// `ctx.Err()`.
    pub fn err(&self) -> Option<&'static str> {
        if self.tokens.iter().any(Token::is_cancelled) {
            Some(CANCELED)
        } else {
            self.deadline.is_some_and(|d| Instant::now() >= d).then_some(DEADLINE)
        }
    }

    /// `<-ctx.Done()`.
    pub async fn done(&self) {
        let deadline = async {
            match self.deadline {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        let any = async {
            match self.tokens.as_slice() {
                [] => std::future::pending().await,
                [one] => one.cancelled().await,
                all => {
                    let mut set = tokio::task::JoinSet::new();
                    for token in all {
                        let token = token.clone();
                        set.spawn(async move { token.cancelled().await });
                    }
                    set.join_next().await;
                }
            }
        };
        tokio::select! { () = deadline => {}, () = any => {} }
    }

    /// Runs the work until this context ends.
    pub async fn run<T>(&self, work: impl Future<Output = Result<T, String>>) -> Result<T, String> {
        tokio::select! {
            result = work => result,
            () = self.done() => Err(self.err().unwrap_or(CANCELED).to_owned()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn a_context_ends_with_its_token_or_its_deadline() {
        let (a, b) = (Token::default(), Token::default());
        let ctx = Ctx::default().with_token(a).with_token(b.clone());
        assert_eq!(ctx.err(), None);
        b.cancel();
        assert_eq!(ctx.run(std::future::pending::<Result<(), String>>()).await.unwrap_err(), CANCELED);
        let ctx = ctx.detached().within(Duration::from_millis(5));
        assert_eq!(ctx.run(std::future::pending::<Result<(), String>>()).await.unwrap_err(), DEADLINE);
        assert_eq!(Ctx::default().run(async { Ok(1) }).await, Ok(1));
    }
}
