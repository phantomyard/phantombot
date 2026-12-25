//! Migration and clean-up of the phantombot and PhantomChat installs that
//! `phantomyard-ai` replaces (S-last, app/PLAN.md).

pub mod alias;
pub mod backup;
pub mod cli;
pub mod detect;
pub mod execute;
pub mod first_run;
pub mod handover;
