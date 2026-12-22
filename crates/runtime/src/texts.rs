//! The texts' registry, built from the parts that render each text ([`sloppod_observe::texts`]).

pub use sloppod_observe::texts::*;

use crate::proposals::ProposalKinds;

/// Each text's hash, from the session prompt, the tools (with the proposal kinds this runtime has), the turn-end
/// judge's prompt and the reviewer's instructions, and the runtime's version.
pub fn registry(proposals: &ProposalKinds, version: Option<String>) -> Texts {
    Texts::new(
        &crate::adapter::prompt_texts(),
        &crate::mcp::tool_texts(proposals),
        &crate::inference::judge_texts(),
        &crate::reviews::review_texts(),
        version,
    )
}

/// The proposal kinds the runtime registers, for listing their tools: they're never asked to reach the database or
/// GitHub.
#[cfg(test)]
pub(crate) async fn builtin_proposals() -> ProposalKinds {
    use base64::Engine;

    let db = sqlx::PgPool::connect_lazy("postgres://unused").unwrap();
    let key = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
    let credentials = std::sync::Arc::new(
        crate::credentials::Credentials::new(
            db.clone(),
            crate::vault::Vault::from_base64(&key).unwrap(),
        )
        .await
        .unwrap(),
    );
    let pushes: std::sync::Arc<dyn crate::github::PushLog> =
        std::sync::Arc::new(crate::github::LocalPushes::default());
    crate::proposals::builtin(
        &db,
        &credentials,
        &pushes,
        Vec::new(),
        sloppod_base::kube_access::KubeAccess::new(Default::default(), None),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_samples_cover_each_part_of_the_texts() {
        let prompts = crate::adapter::prompt_texts().join("\n");
        for part in [
            "# You're a sub-session",
            "You can start sub-sessions of your own",
            "If your work should be split, ask your parent",
            "# Highlighting for the user",
            "# Work items",
            "# Short sessions",
            "Messages that start with `sloppod:` come from the runtime, not the user: the start of a review round",
            "You can also push to owner/other",
            "This session isn't about a repository",
            "Your built-in subagents",
            "  - memory: decisions",
        ] {
            assert!(
                prompts.contains(part),
                "the session prompt samples lack {part:?}"
            );
        }
        let proposals = ProposalKinds::default();
        let tools = crate::mcp::tool_texts(&proposals).join("\n");
        for tool in [
            "submit_review",
            "spawn_session",
            "highlight",
            "copy_to_clipboard",
            "retract_clipboard",
            "show_user",
            "retract_shown",
            "name_session",
            "set_status",
            "add_tag",
            "remove_tag",
            "ask_user",
            "list_work",
            "update_work",
            "sessions_search",
        ] {
            assert!(
                tools.contains(&format!("\"name\":\"{tool}\"")),
                "the tool samples lack {tool}"
            );
        }
        assert!(tools.contains("The user's own endpoints serve these"));
        let judge = crate::inference::judge_texts().join("\n");
        assert!(judge.contains("You check a sub-session's message"));
        assert!(judge.contains("- Sub-session \"title\": doing."));
        let review = crate::reviews::review_texts().join("\n");
        assert!(review.starts_with(crate::reviews::INSTRUCTIONS));
        assert!(review.contains("Review the code on owner/repo as it is"));
        assert!(review.contains("round 2 of"));
    }

    /// What a fully granted work session is given in every turn, in characters (#447): its session prompt, and its
    /// sloppod tools as the JSON they're listed in. A change that grows either past its figure raises the figure in
    /// the same change, so the growth is a decision in the diff; one that shrinks it well below lowers it.
    const PROMPT_BUDGET: usize = 19_656;
    const TOOLS_BUDGET: usize = 57_206;
>>>>>>> origin/main

    #[tokio::test]
    async fn what_every_session_is_given_stays_within_its_budget() {
        let proposals = builtin_proposals().await;
        let prompt = crate::adapter::full_prompt().chars().count();
        let tools = crate::mcp::full_tools(&proposals);
        for name in ["propose_pull_request", "propose_stack", "propose_work_plan"] {
            assert!(
                tools.iter().any(|t| t["name"] == name),
                "the budgeted tools lack {name}"
            );
        }
        let tools: usize = tools.iter().map(|t| t.to_string().chars().count()).sum();
        let mut off = Vec::new();
        for (text, size, budget, name) in [
            ("The session prompt", prompt, PROMPT_BUDGET, "PROMPT_BUDGET"),
            ("The tools", tools, TOOLS_BUDGET, "TOOLS_BUDGET"),
        ] {
            // Roughly four characters to a token.
            let tokens = size / 4;
            if size > budget {
                off.push(format!(
                    "{text}: {size} characters (about {tokens} tokens), over its budget of {budget}: make it \
                     shorter, or raise {name} in {} to {size} if the growth is worth it",
                    file!()
                ));
            } else if size < budget * 98 / 100 {
                off.push(format!(
                    "{text}: {size} characters (about {tokens} tokens), well under its budget of {budget}: \
                     lower {name} in {} to {size}",
                    file!()
                ));
            }
        }
        assert!(off.is_empty(), "{}", off.join("\n"));
    }

    #[test]
    fn each_text_has_its_own_hash() {
        let texts = registry(&ProposalKinds::default(), Some("0.1.2".into()));
        // Rendered from stand-ins, so the same every time.
        assert_eq!(
            texts,
            registry(&ProposalKinds::default(), Some("0.1.2".into()))
        );
        let hashes = [&texts.session, &texts.tools, &texts.judge, &texts.review];
        for (i, a) in hashes.iter().enumerate() {
            for b in &hashes[i + 1..] {
                assert_ne!(a, b);
            }
        }
        let resource: std::collections::HashMap<_, _> = texts.resource().into_iter().collect();
        assert_eq!(resource["sloppod.prompt.session"], texts.session);
        assert_eq!(resource["sloppod.prompt.tools"], texts.tools);
        assert_eq!(resource["sloppod.version"], "0.1.2");
        assert!(!resource.contains_key("sloppod.prompt.judge"));
    }
}
