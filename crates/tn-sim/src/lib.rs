//! The simulation (design §5, §7, §8): minds propose intents, the resolver rules
//! on them, perception rules decide who learns what, and the engine runs the
//! world clock.

pub mod body;
pub mod cartographer;
pub mod channels;
pub mod choices;
pub mod conditions;
pub mod creation;
pub mod describe;
pub mod dice;
pub mod director;
pub mod engine;
pub mod factions;
pub mod health;
pub mod light;
pub mod loops;
pub mod memory;
pub mod mind;
pub mod perceive;
pub mod positions;
pub mod recognize;
pub mod relations;
pub mod resolver;
pub mod timetravel;
pub mod visibility;
pub mod watchers;
pub mod wiki;
pub mod worldbuild;

pub use engine::{Engine, EngineConfig, Growth, StopReason, launch, llm_minds};
pub use mind::{LlmMind, Mind, MindConfig, ScriptedMind, SimError, TurnContext, TurnOutput};
pub use resolver::Resolver;
