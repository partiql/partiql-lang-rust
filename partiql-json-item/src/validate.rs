//! The validator: one pass from left to right with an explicit stack.

use std::str::from_utf8;

use crate::error::TapeError;
use crate::scalar::*;
use crate::tape::*;
use crate::{MAX_DECIMAL_DIGITS, MAX_DECIMAL_PRECISION, MAX_DECIMAL_SCALE};

struct Frame {
    /// The container's first byte.
    start: usize,
    /// Where its offset table starts.
    payload_end: usize,
    /// One past its last byte.
    end: usize,
    count: u32,
    /// How many children have started.
    index: u32,
    is_object: bool,
}

/// Validates one bare node, `b`, with no version byte. The node must fill `b`. `max_depth` is the deepest nesting
/// of arrays and objects allowed, where a scalar is depth 0 and `[]` is depth 1.
///
/// It reads every byte once, and allocates only the stack, at most `max_depth` frames.
pub(crate) fn validate_node(b: &[u8], max_depth: usize) -> Result<(), TapeError> {
    let mut stack: Vec<Frame> = Vec::new();
    let mut pos = 0usize;
    let mut root_done = false;
    loop {
        let limit = match stack.last_mut() {
            Some(top) if top.index == top.count => {
                if pos != top.payload_end {
                    return Err(TapeError::invalid(
                        pos,
                        "the last child does not end at the offset table",
                    ));
                }
                pos = top.end;
                stack.pop();
                if stack.is_empty() {
                    root_done = true;
                }
                continue;
            }
            Some(top) => {
                // The offset of child `index` must be where the previous child ended.
                let entry = top.payload_end + 4 * top.index as usize;
                let offset = u32_at(b, entry)
                    .ok_or(TapeError::invalid(entry, "the offset table is cut short"))?;
                if offset as usize != pos - top.start || pos >= top.payload_end {
                    return Err(TapeError::invalid(
                        entry,
                        "an offset is not where the previous child ends",
                    ));
                }
                top.index += 1;
                if top.is_object {
                    let rest = &b[pos..top.payload_end];
                    let (key, size) = member_key(rest)
                        .ok_or(TapeError::invalid(pos, "a key does not fit in its object"))?;
                    if from_utf8(key).is_err() {
                        return Err(TapeError::invalid(pos + 4, "a key is not UTF-8"));
                    }
                    pos += size;
                }
                top.payload_end
            }
            None if root_done => break,
            None => b.len(),
        };

        let node = &b[pos..limit];
        let tag = *node
            .first()
            .ok_or(TapeError::invalid(pos, "a node is missing"))?;
        if is_container(tag) {
            if stack.len() >= max_depth {
                return Err(TapeError::Depth {
                    position: pos,
                    max: max_depth,
                });
            }
            let c = container(node).ok_or(TapeError::invalid(
                pos,
                "a container's length does not cover its header and table, or does not fit",
            ))?;
            stack.push(Frame {
                start: pos,
                payload_end: pos + c.payload_end,
                end: pos + c.len,
                count: c.count,
                index: 0,
                is_object: tag == TAG_OBJECT,
            });
            pos += CONTAINER_HEADER;
        } else {
            let size = check_scalar(node).map_err(|e| e.shifted(pos))?;
            pos += size;
            if stack.is_empty() {
                root_done = true;
            }
        }
    }
    if pos != b.len() {
        return Err(TapeError::invalid(pos, "bytes follow the root item"));
    }
    Ok(())
}

/// Checks the scalar node at the start of `node` and returns its size. Positions are relative to the node.
pub(crate) fn check_scalar(node: &[u8]) -> Result<usize, TapeError> {
    let tag = node[0];
    if fixed_size(tag).is_none() && tag != TAG_EXACT && tag != TAG_STRING {
        return Err(TapeError::invalid(0, "unknown tag"));
    }
    let size = node_len(node).ok_or(TapeError::invalid(0, "a node does not fit"))?;
    let node = &node[..size];
    match tag {
        TAG_DECIMAL => {
            let mantissa = i128_at(node, 1).unwrap_or(0);
            let scale = u16_at(node, 17).unwrap_or(0);
            let precision = u16_at(node, 19).unwrap_or(0);
            if mantissa.unsigned_abs() >= TEN_POW_38 {
                return Err(TapeError::invalid(
                    1,
                    "a DECIMAL mantissa has more than 38 digits",
                ));
            }
            check_scale_precision(scale, precision, digit_count(mantissa.unsigned_abs()), 17)?;
        }
        TAG_EXACT => {
            let sign = node[1];
            let scale = u16_at(node, 2).unwrap_or(0);
            let precision = u16_at(node, 4).unwrap_or(0);
            let digits = &node[EXACT_HEADER..];
            if sign > 1 {
                return Err(TapeError::invalid(1, "an EXACT sign is not 0 or 1"));
            }
            if digits.len() < 39 || digits.len() > MAX_DECIMAL_DIGITS {
                return Err(TapeError::invalid(
                    6,
                    "an EXACT number does not have 39 to 1000 digits",
                ));
            }
            if let Some(i) = digits.iter().position(|d| !d.is_ascii_digit()) {
                return Err(TapeError::invalid(
                    EXACT_HEADER + i,
                    "an EXACT digit is not 0 to 9",
                ));
            }
            if digits[0] == b'0' {
                return Err(TapeError::invalid(
                    EXACT_HEADER,
                    "an EXACT number has a leading zero",
                ));
            }
            check_scale_precision(scale, precision, digits.len(), 2)?;
        }
        TAG_DOUBLE => {
            let bits = u64_at(node, 1).unwrap_or(0);
            let d = f64::from_bits(bits);
            if !d.is_finite() {
                return Err(TapeError::invalid(1, "a DOUBLE is NaN or an infinity"));
            }
            if bits == (-0.0f64).to_bits() {
                return Err(TapeError::invalid(1, "a DOUBLE is -0.0"));
            }
        }
        TAG_STRING => {
            if from_utf8(&node[5..]).is_err() {
                return Err(TapeError::invalid(5, "a string is not UTF-8"));
            }
        }
        TAG_DATE => date_ok(node, 1)?,
        TAG_TIME => time_ok(node, 1)?,
        TAG_TIME_TZ => {
            time_ok(node, 1)?;
            offset_ok(node, 8)?;
        }
        TAG_TIMESTAMP => {
            date_ok(node, 1)?;
            time_ok(node, 5)?;
        }
        TAG_TIMESTAMP_TZ => {
            date_ok(node, 1)?;
            time_ok(node, 5)?;
            offset_ok(node, 12)?;
        }
        _ => {}
    }
    Ok(size)
}

fn check_scale_precision(
    scale: u16,
    precision: u16,
    digits: usize,
    at: usize,
) -> Result<(), TapeError> {
    if usize::from(scale) > MAX_DECIMAL_SCALE {
        return Err(TapeError::invalid(
            at,
            "a decimal scale is larger than 1000",
        ));
    }
    let precision = usize::from(precision);
    if precision > MAX_DECIMAL_PRECISION {
        return Err(TapeError::invalid(
            at + 2,
            "a decimal precision is larger than 1000",
        ));
    }
    if precision < digits {
        return Err(TapeError::invalid(
            at + 2,
            "a decimal precision is less than its digit count",
        ));
    }
    Ok(())
}

fn date_ok(node: &[u8], at: usize) -> Result<(), TapeError> {
    let d = read_date(node, at).ok_or(TapeError::invalid(at, "a date is cut short"))?;
    check_date(&d).map_err(|r| TapeError::invalid(at, r))
}

fn time_ok(node: &[u8], at: usize) -> Result<(), TapeError> {
    let t = read_time(node, at).ok_or(TapeError::invalid(at, "a time is cut short"))?;
    check_time(&t).map_err(|r| TapeError::invalid(at, r))
}

fn offset_ok(node: &[u8], at: usize) -> Result<(), TapeError> {
    let o = i16_at(node, at).ok_or(TapeError::invalid(at, "an offset is cut short"))?;
    check_offset(o).map_err(|r| TapeError::invalid(at, r))
}
