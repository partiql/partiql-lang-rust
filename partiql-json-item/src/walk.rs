//! A pre-order walk over a whole item, with an explicit stack.
//!
//! The walk follows the rules for bytes that were never validated: it reads children in sequence, so child i+1
//! starts where child i ends, and each child must end inside its parent's payload. It never reads an offset table.
//! It holds at most [`MAX_DEPTH`] frames. When the bytes break a rule, it closes the open containers and stops.

use crate::tape::*;
use crate::MAX_DEPTH;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Token<'a> {
    /// The start of an array or object. `key` is set for an object member, and `at` is where the node starts in
    /// the walked bytes.
    Begin {
        key: Option<&'a [u8]>,
        tag: u8,
        count: u32,
        at: usize,
    },
    /// A scalar or SQL/JSON null, as its whole node.
    Scalar {
        key: Option<&'a [u8]>,
        node: &'a [u8],
    },
    /// The end of the innermost open container.
    End,
}

struct Frame {
    payload_end: usize,
    end: usize,
    remaining: u32,
    is_object: bool,
}

pub(crate) struct Walker<'a> {
    bytes: &'a [u8],
    pos: usize,
    stack: Vec<Frame>,
    started: bool,
    broken: bool,
}

impl<'a> Walker<'a> {
    pub(crate) fn new(node: &'a [u8]) -> Self {
        Walker {
            bytes: node,
            pos: 0,
            stack: Vec::new(),
            started: false,
            broken: false,
        }
    }

    fn close(&mut self) -> Option<Token<'a>> {
        let top = self.stack.pop()?;
        self.pos = top.end;
        Some(Token::End)
    }
}

impl<'a> Iterator for Walker<'a> {
    type Item = Token<'a>;

    fn next(&mut self) -> Option<Token<'a>> {
        if self.broken {
            return self.close();
        }
        let mut key = None;
        let limit = match self.stack.last_mut() {
            Some(top) if top.remaining == 0 || self.pos >= top.payload_end => return self.close(),
            Some(top) => {
                top.remaining -= 1;
                let limit = top.payload_end;
                if top.is_object {
                    let rest = self.bytes.get(self.pos..limit).unwrap_or(&[]);
                    match member_key(rest) {
                        Some((k, size)) => {
                            key = Some(k);
                            self.pos += size;
                        }
                        None => {
                            self.broken = true;
                            return self.close();
                        }
                    }
                }
                limit
            }
            None if self.started => return None,
            None => {
                self.started = true;
                self.bytes.len()
            }
        };
        let node = self.bytes.get(self.pos..limit).unwrap_or(&[]);
        let Some(len) = node_len(node) else {
            self.broken = true;
            return self.close();
        };
        let tag = node[0];
        if is_container(tag) {
            let c = match container(node) {
                Some(c) if self.stack.len() < MAX_DEPTH => c,
                _ => {
                    self.broken = true;
                    return self.close();
                }
            };
            self.stack.push(Frame {
                payload_end: self.pos + c.payload_end,
                end: self.pos + c.len,
                remaining: c.count,
                is_object: tag == TAG_OBJECT,
            });
            let at = self.pos;
            self.pos += CONTAINER_HEADER;
            Some(Token::Begin {
                key,
                tag,
                count: c.count,
                at,
            })
        } else {
            self.pos += len;
            Some(Token::Scalar {
                key,
                node: &node[..len],
            })
        }
    }
}
