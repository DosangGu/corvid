//! Pre-decode wire validation guarding `prost` against unbounded allocations.
//!
//! Using tables generated from `corvid.proto` by `build.rs`, this pass rejects
//! deprecated Protobuf groups, bounds known message nesting depth to `MAX_DEPTH`
//! (32), and enforces repeated-field budgets across merged occurrences of
//! singular child submessages before decoding allocates collections.

#![cfg_attr(not(feature = "compio"), allow(dead_code))]

use std::collections::BTreeMap;

use prost::encoding::{WireType, decode_key, decode_varint};

use crate::framing::FrameError;
use crate::history::{
    HISTORY_COMMAND_BYTES, HISTORY_HYPERLINK_BASE_BYTES, HISTORY_LINE_BASE_BYTES,
    HISTORY_MARK_BASE_BYTES, HISTORY_STYLE_BASE_BYTES, HISTORY_WRAPPED_ROW_BYTES,
};
use crate::{TERMINAL_HISTORY_MAX_BYTES, TERMINAL_HISTORY_MAX_ROWS};

const MAX_DEPTH: usize = 32;
pub(crate) const MAX_REPEATED_FIELDS: usize = 1024;
pub(crate) const TERMINAL_HISTORY_MAX_REPEATED_FIELDS: usize = {
    let row_pair_bytes = HISTORY_LINE_BASE_BYTES + HISTORY_WRAPPED_ROW_BYTES;
    let by_budget = TERMINAL_HISTORY_MAX_BYTES / row_pair_bytes;
    let max_row_pairs = if by_budget < TERMINAL_HISTORY_MAX_ROWS {
        by_budget
    } else {
        TERMINAL_HISTORY_MAX_ROWS
    };
    let remaining_bytes = TERMINAL_HISTORY_MAX_BYTES - max_row_pairs * row_pair_bytes;
    max_row_pairs * 2 + remaining_bytes / HISTORY_STYLE_BASE_BYTES
};

const _: () = {
    assert!(HISTORY_STYLE_BASE_BYTES <= HISTORY_COMMAND_BYTES);
    assert!(HISTORY_STYLE_BASE_BYTES <= HISTORY_HYPERLINK_BASE_BYTES);
    assert!(HISTORY_STYLE_BASE_BYTES <= HISTORY_MARK_BASE_BYTES);
    assert!(HISTORY_LINE_BASE_BYTES + HISTORY_WRAPPED_ROW_BYTES < HISTORY_STYLE_BASE_BYTES);
    assert!(TERMINAL_HISTORY_MAX_REPEATED_FIELDS >= MAX_REPEATED_FIELDS);
};

struct Field {
    tag: u32,
    child: Option<usize>,
    repeated: bool,
    packed_varints: bool,
}

#[derive(Default)]
struct MessageBudget {
    repeated: usize,
    singular: BTreeMap<u32, MessageBudget>,
}

include!(concat!(env!("OUT_DIR"), "/wire_preflight.rs"));

fn max_repeated_fields(shape: usize) -> usize {
    if shape == TERMINAL_HISTORY {
        TERMINAL_HISTORY_MAX_REPEATED_FIELDS
    } else {
        MAX_REPEATED_FIELDS
    }
}

pub(crate) fn envelope(bytes: &[u8]) -> Result<(), FrameError> {
    validate(bytes, ENVELOPE, 1, &mut MessageBudget::default())
}

pub(crate) fn render_header(bytes: &[u8]) -> Result<(), FrameError> {
    validate(bytes, RENDER_HEADER, 1, &mut MessageBudget::default())
}

fn validate(
    mut bytes: &[u8],
    shape: usize,
    depth: usize,
    budget: &mut MessageBudget,
) -> Result<(), FrameError> {
    if depth > MAX_DEPTH {
        return Err(FrameError::NestingLimit);
    }
    let limit = max_repeated_fields(shape);

    while !bytes.is_empty() {
        let (tag, wire_type) = decode_key(&mut bytes)?;
        let field = SHAPES[shape].iter().find(|field| field.tag == tag);
        if field.is_some_and(|field| field.repeated) && wire_type != WireType::LengthDelimited {
            count_element(&mut budget.repeated, limit)?;
        }

        match wire_type {
            WireType::Varint => {
                decode_varint(&mut bytes)?;
            }
            WireType::ThirtyTwoBit => {
                take(&mut bytes, 4)?;
            }
            WireType::SixtyFourBit => {
                take(&mut bytes, 8)?;
            }
            WireType::LengthDelimited => {
                let len = usize::try_from(decode_varint(&mut bytes)?)
                    .map_err(|_| FrameError::MalformedField)?;
                let value = take(&mut bytes, len)?;
                if let Some(field) = field
                    && let Some(child) = field.child
                {
                    let mut independent = MessageBudget::default();
                    let child_budget = if field.repeated {
                        &mut independent
                    } else {
                        // The decoder can merge repeated occurrences of a singular child.
                        budget.singular.entry(tag).or_default()
                    };
                    validate(value, child, depth + 1, child_budget)?;
                }
                if field.is_some_and(|field| field.packed_varints) {
                    count_packed_varints(value, &mut budget.repeated, limit)?;
                } else if field.is_some_and(|field| field.repeated) {
                    count_element(&mut budget.repeated, limit)?;
                }
            }
            // This proto3 contract has no deprecated groups, including in unknown fields.
            WireType::StartGroup | WireType::EndGroup => return Err(FrameError::MalformedField),
        }
    }
    Ok(())
}

fn count_packed_varints(
    mut bytes: &[u8],
    repeated: &mut usize,
    limit: usize,
) -> Result<(), FrameError> {
    while !bytes.is_empty() {
        decode_varint(&mut bytes)?;
        count_element(repeated, limit)?;
    }
    Ok(())
}

fn count_element(repeated: &mut usize, limit: usize) -> Result<(), FrameError> {
    *repeated += 1;
    if *repeated > limit {
        return Err(FrameError::CollectionLimit);
    }
    Ok(())
}

fn take<'a>(bytes: &mut &'a [u8], len: usize) -> Result<&'a [u8], FrameError> {
    let (field, rest) = bytes
        .split_at_checked(len)
        .ok_or(FrameError::MalformedField)?;
    *bytes = rest;
    Ok(field)
}

#[cfg(test)]
mod tests {
    use prost::Message;
    use prost::encoding::{WireType, encode_key, encode_varint};

    use super::*;
    use crate::decode_envelope;
    use crate::history::validate_history;
    use crate::wire::envelope::Body;
    use crate::wire::{Envelope, HistoryStyle, TerminalHistory};

    fn history_at_max_repeated_fields() -> TerminalHistory {
        let style_count = TERMINAL_HISTORY_MAX_REPEATED_FIELDS - TERMINAL_HISTORY_MAX_ROWS * 2;
        TerminalHistory {
            columns: 80,
            lines: vec![String::new(); TERMINAL_HISTORY_MAX_ROWS],
            wrapped_rows: (0..TERMINAL_HISTORY_MAX_ROWS as u32).collect(),
            styles: vec![HistoryStyle::default(); style_count],
            ..Default::default()
        }
    }

    fn history_envelope(history: TerminalHistory) -> Envelope {
        Envelope {
            protocol_major: 1,
            body: Some(Body::TerminalHistory(history)),
            ..Default::default()
        }
    }

    #[test]
    fn terminal_history_preflight_allows_exact_budget_and_rejects_overflow() {
        let history = history_at_max_repeated_fields();
        assert_eq!(TERMINAL_HISTORY_MAX_REPEATED_FIELDS, 12_697);
        assert!(validate_history(&history).is_ok());

        let encoded = history_envelope(history.clone()).encode_to_vec();
        let decoded = decode_envelope(&encoded).expect("exact budget should decode");
        let Some(Body::TerminalHistory(decoded_history)) = decoded.body else {
            panic!("expected TerminalHistory body");
        };
        assert_eq!(decoded_history, history);

        let mut overflow = history;
        overflow.styles.push(HistoryStyle::default());
        assert!(validate_history(&overflow).is_err());
        assert!(matches!(
            decode_envelope(&history_envelope(overflow).encode_to_vec()),
            Err(FrameError::CollectionLimit)
        ));
    }

    #[test]
    fn merged_terminal_history_fragments_share_the_history_budget() {
        let first_half = TERMINAL_HISTORY_MAX_REPEATED_FIELDS / 2;
        let second_half = TERMINAL_HISTORY_MAX_REPEATED_FIELDS - first_half;
        let part = |styles| {
            TerminalHistory {
                columns: 80,
                styles: vec![HistoryStyle::default(); styles],
                ..Default::default()
            }
            .encode_to_vec()
        };

        let mut payload = Vec::new();
        for fragment in [part(first_half), part(second_half)] {
            encode_key(123, WireType::LengthDelimited, &mut payload);
            encode_varint(fragment.len() as u64, &mut payload);
            payload.extend(fragment);
        }

        let Some(Body::TerminalHistory(merged)) = decode_envelope(&payload)
            .expect("merged fragments at limit")
            .body
        else {
            panic!("expected TerminalHistory body");
        };
        assert_eq!(merged.styles.len(), TERMINAL_HISTORY_MAX_REPEATED_FIELDS);

        let extra = part(1);
        encode_key(123, WireType::LengthDelimited, &mut payload);
        encode_varint(extra.len() as u64, &mut payload);
        payload.extend(extra);
        assert!(matches!(
            decode_envelope(&payload),
            Err(FrameError::CollectionLimit)
        ));
    }
}
