//! What both sides of a chat must agree on: a phantom's engine and the chat
//! app (#1283). One copy, used by both.
//!
//! Pure on purpose. Nothing in here opens a socket or a file, starts a thread,
//! reads the clock or logs; times are arguments. That is what lets the same
//! code run in a phantom and in a browser.
pub mod crypto;
pub mod envelope;
pub mod group_control;
pub mod media;
pub mod numbers;
pub mod p2p_signal;
pub mod reactions;
pub mod relay;
pub mod relay_health;
pub mod text;

#[cfg(test)]
mod recorded_tests;
#[cfg(test)]
mod tests;
