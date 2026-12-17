//! The engine seam: our own provider interface.
//!
//! Decision (12-17): the agent loop is ours, built on Rig, but nothing outside
//! `engine/` may name a Rig type. Everything talks to [`Provider`]. If Rig's
//! API churns, or Rig dies, only the adapter behind this trait changes
//! (genai is the reserve backend). PhantomOps metering needs per-call usage and
//! the concrete model id, so both are part of the contract from day one.

use serde::{Deserialize, Serialize};

/// One message in a model conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// Token usage for ONE provider call. Billing attribution reads this.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
}

/// Result of one provider call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Completion {
    /// The concrete model that answered (after any provider-side routing).
    pub model: String,
    pub text: String,
    pub usage: Usage,
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    /// Worth failing over to the next model in the chain.
    #[error("transient provider error: {0}")]
    Transient(String),
    /// Auth, bad request, policy: failing over will not help.
    #[error("fatal provider error: {0}")]
    Fatal(String),
}

/// A model backend. The Rig adapter is the first implementation (Phase 0 spike).
pub trait Provider: Send + Sync {
    /// Stable id, e.g. `openrouter`, `anthropic`.
    fn id(&self) -> &str;

    fn complete(
        &self,
        model: &str,
        messages: &[Message],
    ) -> impl std::future::Future<Output = Result<Completion, ProviderError>> + Send;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Proves the trait is implementable without Rig and stays object-free of it.
    struct Echo;

    impl Provider for Echo {
        fn id(&self) -> &str {
            "echo"
        }

        async fn complete(
            &self,
            model: &str,
            messages: &[Message],
        ) -> Result<Completion, ProviderError> {
            let last = messages
                .last()
                .ok_or_else(|| ProviderError::Fatal("empty conversation".into()))?;
            Ok(Completion {
                model: model.to_string(),
                text: last.content.clone(),
                usage: Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                    cached_input_tokens: 0,
                },
            })
        }
    }

    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        use std::pin::pin;
        use std::task::{Context, Poll, Waker};
        let mut f = pin!(f);
        let mut cx = Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
                return v;
            }
        }
    }

    #[test]
    fn echo_provider_reports_model_and_usage() {
        let msgs = [Message {
            role: Role::User,
            content: "hi".into(),
        }];
        let out = block_on(Echo.complete("test/model", &msgs)).unwrap();
        assert_eq!(out.model, "test/model");
        assert_eq!(out.text, "hi");
        assert_eq!(out.usage.input_tokens, 1);
    }

    #[test]
    fn empty_conversation_is_fatal_not_transient() {
        let err = block_on(Echo.complete("m", &[])).unwrap_err();
        assert!(matches!(err, ProviderError::Fatal(_)));
    }

    #[test]
    fn role_serialises_lowercase() {
        assert_eq!(
            serde_json::to_string(&Role::Assistant).unwrap(),
            "\"assistant\""
        );
    }
}
