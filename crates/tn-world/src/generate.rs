//! Generating world files from a description with a model.
//!
//! The model gets the format spec (docs/world-format.md) and a complete example,
//! writes a whole file, and gets its own load errors back to fix. A draft can be
//! revised by instruction ("add a lighthouse", "make the smuggler an NPC"), which
//! sends the current file and the instruction and asks for the whole file again.

use tn_core::LlmCallId;
use tn_llm::{CallContext, CompletionRequest, ContentBlock, Gateway, LlmError, Message};

use crate::WorldFile;

/// The world file format, as given to the generator.
pub const FORMAT_SPEC: &str = include_str!("../../../docs/world-format.md");
/// A complete example world.
pub const EXAMPLE: &str = include_str!("../../../worlds/amulet.toml");

/// Roles tried in order for generation.
const ROLES: &[&str] = &["worldbuild", "narrator", "ask", "player"];

/// A generated world file. `problem` says why it doesn't load, if it still
/// doesn't after the model's attempts to fix it; the text is kept so a person
/// can fix it by hand.
#[derive(Clone, Debug)]
pub struct Generated {
    pub toml: String,
    pub problem: Option<String>,
    pub calls: Vec<LlmCallId>,
}

/// Whether a world file loads, and if not, why.
pub fn check(text: &str) -> Result<WorldFile, String> {
    let wf = WorldFile::parse(text).map_err(|e| e.to_string())?;
    wf.validate().map_err(|e| e.to_string())?;
    Ok(wf)
}

/// The TOML in a reply: the first fenced block if there is one, else the text.
pub fn extract_toml(reply: &str) -> String {
    let t = reply.trim();
    if let Some(start) = t.find("```") {
        let rest = &t[start + 3..];
        let body = rest.split_once('\n').map_or("", |(_, b)| b);
        let body = body.split("\n```").next().unwrap_or(body);
        return body.trim().to_owned() + "\n";
    }
    t.to_owned() + "\n"
}

fn system() -> String {
    format!(
        "You are a worldbuilder for a multi-agent storytelling engine. You write world files: TOML documents \
         that set up a scenario for AI-played characters to act out. A referee rules on their actions and a \
         narrator turns each character's experience into prose.\n\n\
         Write vivid, concrete, playable worlds: places with clear layouts and exits, characters with distinct \
         voices and goals that pull against each other, and a few objects that matter. Keep everything \
         consistent: every id you refer to must exist.\n\n\
         Reply with the complete world file in one ```toml fenced block and nothing else.\n\n\
         The format:\n\n{FORMAT_SPEC}\n\nA complete example:\n\n```toml\n{EXAMPLE}```"
    )
}

/// Write a new world file from a description, or revise `current` by
/// `instructions`. Up to three attempts, each told why the last didn't load.
/// `profile` picks a model profile instead of the `worldbuild` role's.
pub async fn generate(
    gateway: &Gateway,
    ctx: &CallContext,
    description: &str,
    current: Option<&str>,
    instructions: Option<&str>,
    profile: Option<&str>,
) -> Result<Generated, LlmError> {
    let role = match profile {
        Some(_) => &ROLES[0],
        None => ROLES
            .iter()
            .find(|r| gateway.profile_for_role(r).is_some())
            .ok_or_else(|| LlmError::UnknownRole("worldbuild".into()))?,
    };
    let ctx = CallContext {
        role: (*role).into(),
        ..ctx.clone()
    };
    let ask = match (
        current,
        instructions.map(str::trim).filter(|i| !i.is_empty()),
    ) {
        (Some(cur), Some(instr)) => format!(
            "The world was described as:\n{description}\n\nThe current world file:\n```toml\n{cur}```\n\n\
             Revise it as follows, keeping everything else unless the change requires otherwise:\n{instr}\n\n\
             Reply with the whole revised file."
        ),
        _ => format!("Write a world file for this description:\n{description}"),
    };
    let mut req = CompletionRequest::new()
        .system_cached(system())
        .user(ask)
        .max_tokens(16000);
    if let Some(p) = profile {
        req = req.profile(p);
    }
    let mut calls = Vec::new();
    let mut last = Generated {
        toml: current.unwrap_or_default().to_owned(),
        problem: Some("the model wrote nothing".into()),
        calls: Vec::new(),
    };
    for _ in 0..3 {
        let out = gateway.complete(&ctx, &req).await?;
        calls.push(LlmCallId(out.id));
        let reply = out.response.text();
        let toml = extract_toml(&reply);
        match check(&toml) {
            Ok(_) => {
                return Ok(Generated {
                    toml,
                    problem: None,
                    calls,
                });
            }
            Err(problem) => {
                req.messages
                    .push(Message::assistant(vec![ContentBlock::text(reply)]));
                req.messages.push(Message::user(format!(
                    "That file doesn't load: {problem}\nFix it and reply with the whole corrected file."
                )));
                last = Generated {
                    toml,
                    problem: Some(problem),
                    calls: calls.clone(),
                };
            }
        }
    }
    Ok(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use tn_llm::mock::MockBackend;
    use tn_llm::{LlmBackend, LlmConfig, MemorySink};

    const CONFIG: &str = r#"
[backends.mock]
type = "openai_compatible"
base_url = "http://unused/v1"

[models.m]
backend = "mock"
model = "mock"
price_per_mtok = { input = 0.0, output = 0.0 }
max_output_tokens = 16000

[roles]
worldbuild = "m"

[budget]
daily_usd = 10.0
monthly_usd = 300.0
"#;

    const SMALL: &str = r#"
[world]
name = "Lighthouse"

[[location]]
id = "rock"
name = "The Rock"
description = "A wet rock."

[[character]]
id = "keeper"
name = "The Keeper"
in = "rock"
description = "An old keeper."
"#;

    async fn gateway(mock: Arc<MockBackend>) -> Gateway {
        let cfg: LlmConfig = toml::from_str(CONFIG).unwrap();
        let mut backends: HashMap<String, Arc<dyn LlmBackend>> = HashMap::new();
        backends.insert("mock".into(), mock);
        Gateway::with_backends(&cfg, backends, Arc::new(MemorySink::default()))
            .await
            .unwrap()
    }

    #[test]
    fn the_spec_and_example_load() {
        assert!(FORMAT_SPEC.contains("[[character]]"));
        check(EXAMPLE).unwrap();
    }

    #[test]
    fn toml_is_taken_from_a_fence() {
        assert_eq!(extract_toml("Here:\n```toml\na = 1\n```\nDone."), "a = 1\n");
        assert_eq!(extract_toml("a = 1"), "a = 1\n");
    }

    #[tokio::test]
    async fn a_broken_file_is_sent_back_to_be_fixed() {
        let mock = Arc::new(MockBackend::new("mock"));
        let broken = SMALL.replace("in = \"rock\"", "in = \"nowhere\"");
        mock.push_text(&format!("```toml\n{broken}```"), 10, 10);
        mock.push_text(&format!("```toml\n{SMALL}```"), 10, 10);
        let gw = gateway(mock.clone()).await;
        let g = generate(
            &gw,
            &CallContext::default(),
            "a lighthouse",
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(g.problem, None);
        assert_eq!(g.calls.len(), 2);
        check(&g.toml).unwrap();
        let second = &mock.requests.lock().unwrap()[1];
        let last = serde_json::to_string(second.messages.last().unwrap()).unwrap();
        assert!(
            last.contains("doesn't load") && last.contains("nowhere"),
            "{last}"
        );
    }

    #[tokio::test]
    async fn revisions_send_the_current_file_and_instructions() {
        let mock = Arc::new(MockBackend::new("mock"));
        mock.push_text(&format!("```toml\n{SMALL}```"), 10, 10);
        let gw = gateway(mock.clone()).await;
        generate(
            &gw,
            &CallContext::default(),
            "a lighthouse",
            Some(SMALL),
            Some("add a gull"),
            None,
        )
        .await
        .unwrap();
        let req = serde_json::to_string(&mock.requests.lock().unwrap()[0]).unwrap();
        assert!(req.contains("add a gull") && req.contains("The Keeper"));
    }

    #[tokio::test]
    async fn gives_up_after_three_tries_but_keeps_the_text() {
        let mock = Arc::new(MockBackend::new("mock"));
        for _ in 0..3 {
            mock.push_text("```toml\n[world]\n```", 10, 10);
        }
        let gw = gateway(mock).await;
        let g = generate(&gw, &CallContext::default(), "x", None, None, None)
            .await
            .unwrap();
        assert!(g.problem.is_some());
        assert_eq!(g.toml, "[world]\n");
    }
}
