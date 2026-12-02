//! Stories (design §10): a character's perspective split into scenes and
//! rendered as prose by the narrator, with renders cached per branch, scene and
//! style.

pub mod narrator;
pub mod scenes;

pub use narrator::{
    Interiority, Narrator, Person, StoryError, StoryScene, Style, Tense, story, style_key,
};
pub use scenes::{Item, ItemKind, Scene, SceneRules, scene_at, scenes};

#[cfg(test)]
mod tests;
