//! The simulation (design §5, §7, §8). Phase 0 holds only the mind interface and a
//! scripted mind for tests; the scheduler, resolver and LLM minds arrive in phase 1.

pub mod mind;

pub use mind::{Mind, ScriptedMind, SimError, TurnContext};
