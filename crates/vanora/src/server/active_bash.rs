use crate::protocol::SessionActiveBash;

const MAX_COMMAND_BYTES: usize = 8 * 1024;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;

pub(super) fn start(
    execution_id: String,
    id: Option<String>,
    command: &str,
    exclude_from_context: bool,
) -> SessionActiveBash {
    let preview = bounded_prefix(command, MAX_COMMAND_BYTES);
    SessionActiveBash {
        execution_id,
        id,
        command: preview.to_owned(),
        command_truncated: preview.len() < command.len(),
        exclude_from_context,
        output: String::new(),
        truncated: false,
    }
}

pub(super) fn append_output(active: &mut SessionActiveBash, delta: &str) {
    let output = &mut active.output;
    if delta.len() >= MAX_OUTPUT_BYTES {
        active.truncated |= !output.is_empty() || delta.len() > MAX_OUTPUT_BYTES;
        let start = delta.ceil_char_boundary(delta.len() - MAX_OUTPUT_BYTES);
        output.clear();
        output.push_str(&delta[start..]);
        return;
    }

    let available = MAX_OUTPUT_BYTES - delta.len();
    if output.len() > available {
        let start = output.ceil_char_boundary(output.len() - available);
        output.drain(..start);
        active.truncated = true;
    }
    output.push_str(delta);
}

pub(super) fn bounded_prefix(input: &str, max_bytes: usize) -> &str {
    &input[..input.floor_char_boundary(max_bytes)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_preview_cuts_at_a_utf8_boundary() {
        let prefix = "a".repeat(MAX_COMMAND_BYTES - 1);
        let command = format!("{prefix}🙂");
        let active = start(
            "execution-1".into(),
            Some("request-1".into()),
            &command,
            true,
        );
        assert_eq!(active.command, prefix);
        assert!(active.command_truncated);
        assert!(!active.truncated);
        assert!(active.output.is_empty());
        assert!(active.exclude_from_context);
        assert_eq!(active.execution_id, "execution-1");
        assert_eq!(active.id.as_deref(), Some("request-1"));
        assert_eq!(bounded_prefix("é", 1), "");
        assert_eq!(bounded_prefix("é", 8), "é");
    }

    #[test]
    fn oversized_delta_replaces_old_output_with_its_utf8_suffix() {
        let mut active = start("execution-1".into(), None, "command", false);
        append_output(&mut active, "earlier output");
        let tail = "b".repeat(MAX_OUTPUT_BYTES - 1);
        append_output(&mut active, &format!("removed🙂{tail}"));

        assert_eq!(active.output, tail);
        assert!(active.truncated);
        assert!(!active.command_truncated);
    }

    #[test]
    fn rolling_output_keeps_its_suffix_in_order() {
        let mut active = start("execution-1".into(), None, "command", false);
        let tail = "b".repeat(MAX_OUTPUT_BYTES - "🙂".len());
        append_output(&mut active, &format!("🙂{tail}"));
        assert_eq!(active.output.len(), MAX_OUTPUT_BYTES);
        assert!(!active.truncated);

        append_output(&mut active, "1");
        assert_eq!(active.output, format!("{tail}1"));
        assert!(active.truncated);

        append_output(&mut active, "23456");
        assert_eq!(active.output, format!("{}123456", &tail[2..]));
        assert_eq!(active.output.len(), MAX_OUTPUT_BYTES);
    }
}
