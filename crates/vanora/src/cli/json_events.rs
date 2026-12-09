//! Pi JSON event mapping shared with the headless server.

pub(crate) use crate::runtime::pi_events::{PiJsonEventMapper, pi_usage};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{AgentEvent, AssistantStreamEvent};
    use serde_json::json;

    #[test]
    fn pi_json_stream_omits_runtime_diagnostics_but_keeps_settlement() {
        let mut mapper = PiJsonEventMapper::default();

        assert!(
            mapper
                .map(AgentEvent::Warning {
                    message: "internal warning".to_owned(),
                })
                .unwrap()
                .is_empty()
        );
        assert!(mapper.map(AgentEvent::AgentCancelled).unwrap().is_empty());
        assert_eq!(
            mapper
                .map(AgentEvent::AgentSettled { aborted: true })
                .unwrap(),
            vec![json!({"type": "agent_settled", "aborted": true})],
        );
    }

    #[test]
    fn streaming_updates_carry_the_latest_provider_usage() {
        let mut mapper = PiJsonEventMapper::default();
        mapper.map(AgentEvent::AgentStart).unwrap();
        for event in [
            AssistantStreamEvent::Start,
            AssistantStreamEvent::TextStart { content_index: 0 },
            AssistantStreamEvent::TextDelta {
                content_index: 0,
                delta: "hello".to_owned(),
            },
        ] {
            mapper.map(AgentEvent::AssistantStream { event }).unwrap();
        }
        assert!(
            mapper
                .map(AgentEvent::AssistantStream {
                    event: AssistantStreamEvent::TextEnd {
                        content_index: 0,
                        content: "hello".to_owned(),
                    },
                })
                .unwrap()
                .is_empty()
        );
        let records = mapper
            .map(AgentEvent::AssistantStream {
                event: AssistantStreamEvent::Done {
                    stop_reason: Some("stop".to_owned()),
                    usage: Some(crate::runtime::ProviderUsage {
                        input_tokens: 100,
                        output_tokens: 5,
                        cache_read_tokens: 3,
                        cache_write_tokens: 2,
                        total_tokens: 110,
                        ..crate::runtime::ProviderUsage::default()
                    }),
                },
            })
            .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["assistantMessageEvent"]["type"], "text_end");
        assert_eq!(records[0]["usage"]["input"], json!(100));
        assert_eq!(records[0]["usage"]["output"], json!(5));
        assert_eq!(records[0]["usage"]["cacheRead"], json!(3));
        assert_eq!(records[0]["usage"]["cacheWrite"], json!(2));
        assert_eq!(records[0]["usage"]["totalTokens"], json!(110));
    }

    #[test]
    fn session_info_event_omits_an_unset_name() {
        let mut mapper = PiJsonEventMapper::default();

        assert_eq!(
            mapper
                .map(AgentEvent::SessionInfoChanged { name: None })
                .unwrap(),
            vec![json!({"type": "session_info_changed"})],
        );
        assert_eq!(
            mapper
                .map(AgentEvent::SessionInfoChanged {
                    name: Some("work".to_owned()),
                })
                .unwrap(),
            vec![json!({"type": "session_info_changed", "name": "work"})],
        );
    }

    #[test]
    fn compaction_events_match_pi_json_shapes() {
        let mut mapper = PiJsonEventMapper::default();

        assert_eq!(
            mapper
                .map(AgentEvent::CompactionStart {
                    reason: crate::runtime::CompactionReason::Threshold,
                })
                .unwrap(),
            vec![json!({"type": "compaction_start", "reason": "threshold"})],
        );
        assert_eq!(
            mapper
                .map(AgentEvent::CompactionEnd {
                    reason: crate::runtime::CompactionReason::Overflow,
                    result: Some(crate::runtime::ManualCompactionResult {
                        summary: Some("summary".to_owned()),
                        tokens_before: 150_000,
                        estimated_tokens_after: 32_000,
                        first_kept_entry_id: Some("entry-1".to_owned()),
                        retained_messages: 3,
                        usage: None,
                    }),
                    aborted: false,
                    will_retry: true,
                    error_message: None,
                })
                .unwrap(),
            vec![json!({
                "type": "compaction_end",
                "reason": "overflow",
                "result": {
                    "summary": "summary",
                    "firstKeptEntryId": "entry-1",
                    "tokensBefore": 150_000,
                    "estimatedTokensAfter": 32_000,
                },
                "aborted": false,
                "willRetry": true,
            })],
        );
        assert_eq!(
            mapper
                .map(AgentEvent::CompactionEnd {
                    reason: crate::runtime::CompactionReason::Manual,
                    result: None,
                    aborted: false,
                    will_retry: false,
                    error_message: Some("Compaction failed: provider error".to_owned()),
                })
                .unwrap(),
            vec![json!({
                "type": "compaction_end",
                "reason": "manual",
                "aborted": false,
                "willRetry": false,
                "errorMessage": "Compaction failed: provider error",
            })],
        );
    }
}
