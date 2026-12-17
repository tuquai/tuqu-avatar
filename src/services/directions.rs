//! Stage directions in a reply, such as （抬头，烛火映在脸上）: a role-playing model writes them, and the
//! TTS would read them out. `DirectionFilter` takes them out of the stream before the sentence
//! splitter (which would cut at the comma inside one), and `PROMPT` asks the model not to write them.
//! Only the model's replies are filtered: text the operator types to be read out is spoken as it is.
//! (Python utils/stage_directions.py.)

pub const PROMPT: &str = "只写说出口的话，不要用括号写动作、神态或旁白。";
const OPENERS: [char; 2] = ['（', '('];
const CLOSERS: [char; 2] = ['）', ')'];
const MAX_LEN: usize = 60; // chars a bracket stays open before it is taken for plain text after all

/// `feed(piece)` gives what may be spoken now, `flush()` the rest. From an opening bracket on, text
/// is held back until the bracket closes (and the direction is dropped) or grows past `MAX_LEN`
/// (and is spoken, without the bracket).
#[derive(Debug, Default)]
pub struct DirectionFilter {
    buf: String,
    pub dropped: usize,
}

impl DirectionFilter {
    pub fn feed(&mut self, text: &str) -> String {
        self.buf.push_str(text);
        let mut out = String::new();
        loop {
            let Some(start) = self.buf.find(OPENERS) else {
                out.push_str(&std::mem::take(&mut self.buf));
                break;
            };
            out.push_str(&self.buf[..start]);
            let rest = self.buf[start..].to_owned();
            if let Some(end) = rest.find(CLOSERS) {
                self.dropped += 1;
                let close = rest[end..].chars().next().map_or(0, char::len_utf8);
                self.buf = rest[end + close..].to_owned();
                continue;
            }
            if rest.chars().count() > MAX_LEN {
                // no direction is this long: an aside, said without its bracket
                let open = rest.chars().next().map_or(0, char::len_utf8);
                out.push_str(&rest[open..]);
                self.buf.clear();
                break;
            }
            self.buf = rest; // wait for the closing bracket
            break;
        }
        out
    }

    /// The reply ended: a bracket still open is a direction cut short, dropped.
    pub fn flush(&mut self) -> String {
        if !self.buf.is_empty() {
            self.dropped += 1;
            let start: String = self.buf.chars().take(40).collect();
            tracing::info!("stage direction never closed, dropped: {start}");
            self.buf.clear();
        }
        String::new()
    }
}
