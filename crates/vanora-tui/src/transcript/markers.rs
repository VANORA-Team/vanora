//! Transcript markers and summary cards.

use super::*;

pub(crate) fn tool_detail_marker(detail_id: u64) -> String {
    format!("{TOOL_DETAIL_MARKER_PREFIX}{detail_id}{TOOL_DETAIL_MARKER_SUFFIX}")
}

pub(crate) fn bash_block_marker(bash_id: u64) -> String {
    format!("{BASH_BLOCK_MARKER_PREFIX}{bash_id}{TOOL_DETAIL_MARKER_SUFFIX}")
}

pub(crate) fn transcript_image_marker(index: usize) -> String {
    format!("{TRANSCRIPT_IMAGE_MARKER_PREFIX}{index}{TOOL_DETAIL_MARKER_SUFFIX}")
}

/// `text` with every tool detail marker named in `detail_ids` and bash block marker named in
/// `bash_ids` moved to its new id, and every image marker below `preview_count` moved up by
/// `preview_offset`, in one pass.
///
/// Each marker is read once from the old numbering, so a new id that an old marker still holds is
/// never renamed a second time. Markers outside all ranges, and bodies that are not the canonical
/// number a marker is written with, are copied unchanged, the way an exact replace left them.
pub(crate) fn renumber_transcript_markers(
    text: &str,
    detail_ids: &HashMap<u64, u64>,
    bash_ids: &HashMap<u64, u64>,
    preview_offset: usize,
    preview_count: usize,
) -> String {
    /// The marker body when it is the canonical decimal number a marker is written with.
    fn canonical_number<T: std::str::FromStr + ToString>(body: &str) -> Option<T> {
        let number = body.parse::<T>().ok()?;
        (number.to_string() == body).then_some(number)
    }

    let mut renumbered = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(lead) = rest.find(TRANSCRIPT_MARKER_LEAD) {
        renumbered.push_str(&rest[..lead]);
        let from_lead = &rest[lead..];
        let prefix = [
            TOOL_DETAIL_MARKER_PREFIX,
            BASH_BLOCK_MARKER_PREFIX,
            TRANSCRIPT_IMAGE_MARKER_PREFIX,
        ]
        .into_iter()
        .find(|prefix| from_lead.starts_with(prefix));
        // Only a whole marker with a canonical number is one; anything else is text, and the scan
        // resumes right after its lead so a marker that follows is still found.
        let marker = prefix.and_then(|prefix| {
            let body = &from_lead[prefix.len()..];
            let end = body.find(TOOL_DETAIL_MARKER_SUFFIX)?;
            let length = prefix.len() + end + TOOL_DETAIL_MARKER_SUFFIX.len_utf8();
            let renamed = if prefix == TOOL_DETAIL_MARKER_PREFIX {
                let old_id = canonical_number::<u64>(&body[..end])?;
                detail_ids
                    .get(&old_id)
                    .map(|new_id| tool_detail_marker(*new_id))
            } else if prefix == BASH_BLOCK_MARKER_PREFIX {
                let old_id = canonical_number::<u64>(&body[..end])?;
                bash_ids
                    .get(&old_id)
                    .map(|new_id| bash_block_marker(*new_id))
            } else {
                let index = canonical_number::<usize>(&body[..end])?;
                (index < preview_count).then(|| transcript_image_marker(preview_offset + index))
            };
            Some((length, renamed))
        });
        match marker {
            Some((length, renamed)) => {
                match renamed {
                    Some(renamed) => renumbered.push_str(&renamed),
                    None => renumbered.push_str(&from_lead[..length]),
                }
                rest = &from_lead[length..];
            }
            None => {
                renumbered.push(TRANSCRIPT_MARKER_LEAD);
                rest = &from_lead[TRANSCRIPT_MARKER_LEAD.len_utf8()..];
            }
        }
    }
    renumbered.push_str(rest);
    renumbered
}

/// The marker that opens one collapsible summary card in the transcript text.
pub(crate) fn summary_card_marker(
    kind: SummaryCardKind,
    tokens_before: u64,
    id: EntryId,
    name: &str,
) -> String {
    let name = match kind {
        SummaryCardKind::Skill => format!(":{}", encode_summary_card_name(name)),
        SummaryCardKind::Compaction | SummaryCardKind::Branch => String::new(),
    };
    format!(
        "{SUMMARY_CARD_START_MARKER_PREFIX}{}:{tokens_before}:{id}{name}{TOOL_DETAIL_MARKER_SUFFIX}",
        kind.marker_name()
    )
}

/// The card a summary marker names, as the parser reads it back from the text.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SummaryCard {
    pub(crate) kind: SummaryCardKind,
    pub(crate) tokens_before: u64,
    pub(crate) id: EntryId,
    /// A skill card's name; the summary kinds leave it empty.
    pub(crate) name: String,
}

impl SummaryCard {
    /// The one-line title a collapsed card shows.
    fn collapsed_title(&self) -> String {
        self.kind
            .summary_title(self.tokens_before)
            .unwrap_or_else(|| self.name.clone())
    }

    /// The bold heading an open card shows above its body.
    pub(crate) fn heading(&self) -> String {
        self.kind
            .summary_heading(self.tokens_before)
            .unwrap_or_else(|| self.name.clone())
    }
}

/// Which collapsible card a marker carries; they share pi's card frame and differ in their label.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SummaryCardKind {
    Compaction,
    Branch,
    Skill,
}

impl SummaryCardKind {
    fn marker_name(self) -> &'static str {
        match self {
            Self::Compaction => "compaction",
            Self::Branch => "branch",
            Self::Skill => "skill",
        }
    }

    fn from_marker_name(name: &str) -> Option<Self> {
        match name {
            "compaction" => Some(Self::Compaction),
            "branch" => Some(Self::Branch),
            "skill" => Some(Self::Skill),
            _ => None,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Compaction => "[compaction]",
            Self::Branch => "[branch]",
            Self::Skill => "[skill]",
        }
    }

    /// pi's collapsed line: a compaction names the tokens it replaced, a branch summary does not.
    ///
    /// A skill card has no summary title; it shows its name instead.
    fn summary_title(self, tokens_before: u64) -> Option<String> {
        match self {
            Self::Compaction if tokens_before > 0 => {
                Some(format!("Compacted from {tokens_before} tokens"))
            }
            Self::Compaction => Some("Compacted".to_owned()),
            Self::Branch => Some("Branch summary".to_owned()),
            Self::Skill => None,
        }
    }

    /// pi's markdown heading above the summary body, which a skill card replaces with its name.
    fn summary_heading(self, tokens_before: u64) -> Option<String> {
        match self {
            Self::Branch => Some("Branch Summary".to_owned()),
            Self::Compaction => self.summary_title(tokens_before),
            Self::Skill => None,
        }
    }
}

/// Reads the `<kind>:<tokensBefore>:<entry id>[:<skill name>]` payload between the marker prefix
/// and suffix. Older markers without the skill name field keep parsing.
pub(crate) fn summary_card_from_marker(marker: &str) -> Option<SummaryCard> {
    let mut fields = marker.splitn(4, ':');
    let kind = SummaryCardKind::from_marker_name(fields.next()?)?;
    let tokens_before = fields.next()?.parse::<u64>().ok()?;
    let id = fields.next()?.parse::<EntryId>().ok()?;
    let name = match kind {
        SummaryCardKind::Skill => decode_summary_card_name(fields.next()?)?,
        SummaryCardKind::Compaction | SummaryCardKind::Branch => String::new(),
    };
    Some(SummaryCard {
        kind,
        tokens_before,
        id,
        name,
    })
}

/// Encodes a skill name into one marker field: bytes outside the marker-safe set become `%XX`, so
/// a name cannot end the marker or add a field.
fn encode_summary_card_name(name: &str) -> String {
    let mut encoded = String::with_capacity(name.len());
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Reverses [`encode_summary_card_name`]; a malformed field decodes to `None` and the marker is
/// dropped as invalid.
fn decode_summary_card_name(encoded: &str) -> Option<String> {
    let bytes = encoded.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = encoded.get(index + 1..index + 3)?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

/// The card rows of a collapsed summary: pi's bold label and one summary row naming its title and
/// the key that opens it. A skill card puts its label, name, and hint on one row.
pub(crate) fn summary_card_collapsed_rows(
    card: &SummaryCard,
    expand_key: &str,
) -> Vec<Line<'static>> {
    let label = |text: &'static str| {
        widgets::text::span(
            theme::fg("customMessageLabel").add_modifier(Modifier::BOLD),
            text,
        )
    };
    let text_style = theme::fg("customMessageText");
    if card.kind == SummaryCardKind::Skill {
        return vec![widgets::text::line(vec![
            label(card.kind.label()),
            widgets::text::span(text_style, format!(" {}", card.name)),
            widgets::text::span(text_style, " ("),
            widgets::text::span(theme::fg("dim"), expand_key.to_lowercase()),
            widgets::text::span(text_style, " to expand)"),
        ])];
    }
    let label = widgets::text::line(vec![label(card.kind.label())]);
    let summary = widgets::text::line(vec![
        widgets::text::span(text_style, format!("{} (", card.collapsed_title())),
        widgets::text::span(theme::fg("dim"), expand_key.to_lowercase()),
        widgets::text::span(text_style, " to expand)"),
    ]);
    vec![
        label,
        widgets::text::line(Vec::new()),
        summary,
        widgets::text::line(Vec::new()),
    ]
}

/// The rows an open summary card starts with: pi's bold label, a blank row, and the bold heading
/// above the markdown body that follows them. A skill card's heading is its name.
pub(crate) fn summary_card_expanded_header_rows(card: &SummaryCard) -> Vec<Line<'static>> {
    let label = widgets::text::line(vec![widgets::text::span(
        theme::fg("customMessageLabel").add_modifier(Modifier::BOLD),
        card.kind.label(),
    )]);
    let heading = widgets::text::line(vec![widgets::text::span(
        theme::fg("customMessageText").add_modifier(Modifier::BOLD),
        card.heading(),
    )]);
    vec![
        label,
        widgets::text::line(Vec::new()),
        heading,
        widgets::text::line(Vec::new()),
    ]
}
