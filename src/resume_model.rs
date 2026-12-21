use crate::adapters::shell_quote;
use crate::sessions::SessionRecord;
use std::path::Path;

const FAMILIES: [&str; 4] = ["opus", "sonnet", "haiku", "fable"];

pub fn claude_flags(record: &SessionRecord) -> String {
    crate::paths::tool_home(record.tool)
        .map_or_else(|_| String::new(), |home| claude_flags_in(record, &home))
}

fn claude_flags_in(record: &SessionRecord, home: &Path) -> String {
    let Some(reply) = record.transcript_path.as_deref().and_then(last_reply) else {
        return String::new();
    };
    let mut flags = format!(" --model {}", shell_quote(reply.family));
    if let Some(effort) = reply
        .effort
        .filter(|_| resolves_to(home, reply.family).as_deref() == Some(reply.model.as_str()))
    {
        flags.push_str(" --effort ");
        flags.push_str(&shell_quote(&effort));
    }
    flags
}

struct LastReply {
    model: String,
    family: &'static str,
    effort: Option<String>,
}

fn last_reply(transcript: &Path) -> Option<LastReply> {
    crate::continuation::judge_backward(transcript, |entry| {
        let model = entry["message"]["model"].as_str();
        if entry["type"] != "assistant"
            || entry["isSidechain"] == true
            || model == Some("<synthetic>")
        {
            return None;
        }
        Some(model.and_then(|model| {
            Some(LastReply {
                family: family_of(model)?,
                model: model.to_string(),
                effort: entry["effort"].as_str().map(str::to_string),
            })
        }))
    })
    .flatten()
}

fn family_of(model: &str) -> Option<&'static str> {
    model
        .split('-')
        .find_map(|word| FAMILIES.into_iter().find(|family| *family == word))
}

fn resolves_to(home: &Path, alias: &str) -> Option<String> {
    std::fs::read_dir(home.join("cache/model-catalog"))
        .ok()?
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().ends_with("-cc.json"))
        .filter_map(|entry| {
            serde_json::from_slice::<serde_json::Value>(&std::fs::read(entry.path()).ok()?).ok()
        })
        .max_by_key(|catalog| catalog["fetchedAt"].as_u64())
        .and_then(|catalog| {
            catalog["catalog"]["config"]["provider_alias_targets"][alias]["default"]
                .as_str()
                .map(str::to_string)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn with_transcript(home: &Path, entries: &[serde_json::Value]) -> SessionRecord {
        let transcript = home.join("transcript.jsonl");
        std::fs::write(
            &transcript,
            entries
                .iter()
                .map(|entry| entry.to_string() + "\n")
                .collect::<String>(),
        )
        .unwrap();
        let mut record = SessionRecord::new(
            crate::tool("claude"),
            "abc".to_string(),
            None,
            None,
            home.to_path_buf(),
            None,
            None,
            None,
        );
        record.transcript_path = Some(transcript);
        record
    }

    fn reply(model: &str, effort: &str) -> serde_json::Value {
        json!({"type": "assistant", "effort": effort, "message": {"model": model, "content": []}})
    }

    fn catalog(home: &Path, account: &str, fetched_at: u64, opus: &str) {
        let folder = home.join("cache/model-catalog");
        std::fs::create_dir_all(&folder).unwrap();
        let catalog = json!({"version": 2, "fetchedAt": fetched_at, "catalog": {"config": {
            "provider_alias_targets": {
                "opus": {"default": opus, "per_provider": {"gateway": "claude-opus-5-5"}},
                "sonnet": {"default": "claude-sonnet-5-6"}
            }
        }}});
        std::fs::write(
            folder.join(format!("{account}-cc.json")),
            catalog.to_string(),
        )
        .unwrap();
        std::fs::write(
            folder.join(format!("{account}-cc.badges.json")),
            json!({"fetchedAt": u64::MAX}).to_string(),
        )
        .unwrap();
    }

    #[test]
    fn a_model_belongs_to_the_family_its_id_names() {
        assert_eq!(family_of("claude-opus-5-5"), Some("opus"));
        assert_eq!(family_of("claude-haiku-4-5-20251001"), Some("haiku"));
        assert_eq!(family_of("claude-3-5-sonnet-20241022"), Some("sonnet"));
        assert_eq!(family_of("gpt-5"), None);
        assert_eq!(family_of("claude-opuscule"), None);
    }

    #[test]
    fn the_effort_carries_over_only_while_the_alias_resolves_to_the_same_model() {
        let home = tempfile::tempdir().unwrap();
        let record = with_transcript(home.path(), &[reply("claude-opus-5-5", "xhigh")]);
        assert_eq!(claude_flags_in(&record, home.path()), " --model 'opus'");

        catalog(home.path(), "account", 1, "claude-opus-5-5");
        assert_eq!(
            claude_flags_in(&record, home.path()),
            " --model 'opus' --effort 'xhigh'"
        );

        catalog(home.path(), "newer-account", 2, "claude-opus-5-6");
        assert_eq!(claude_flags_in(&record, home.path()), " --model 'opus'");
    }

    #[test]
    fn the_last_real_reply_of_the_main_conversation_decides() {
        let home = tempfile::tempdir().unwrap();
        catalog(home.path(), "account", 1, "claude-opus-5-6");
        let record = with_transcript(
            home.path(),
            &[
                reply("claude-opus-5-5", "max"),
                reply("claude-sonnet-5-6", "medium"),
                json!({"type": "assistant", "isSidechain": true, "effort": "low",
                       "message": {"model": "claude-haiku-5-5"}}),
                json!({"type": "assistant", "message": {"model": "<synthetic>"}}),
                json!({"type": "user", "message": {"role": "user", "content": "go on"}}),
            ],
        );
        assert_eq!(
            claude_flags_in(&record, home.path()),
            " --model 'sonnet' --effort 'medium'"
        );
    }

    #[test]
    fn a_transcript_without_a_known_model_resumes_as_before() {
        let home = tempfile::tempdir().unwrap();
        catalog(home.path(), "account", 1, "claude-opus-5-5");
        for last in [
            json!({"type": "assistant", "effort": "xhigh", "message": {"content": []}}),
            reply("gpt-5", "high"),
        ] {
            let record = with_transcript(home.path(), &[reply("claude-opus-5-5", "xhigh"), last]);
            assert_eq!(claude_flags_in(&record, home.path()), "");
        }
        let record = with_transcript(home.path(), &[json!({"type": "summary"})]);
        assert_eq!(claude_flags_in(&record, home.path()), "");
        let mut untracked = record.clone();
        untracked.transcript_path = None;
        assert_eq!(claude_flags_in(&untracked, home.path()), "");
    }
}
