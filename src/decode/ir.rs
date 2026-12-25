//! The format-neutral shape every response is read into: a complete response,
//! and the stream events it is made of.

#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// JSON-encoded arguments.
    pub arguments: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// Every input token, cached or not.
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StopReason {
    #[default]
    End,
    MaxTokens,
    ToolUse,
    StopSequence,
    ContentFilter,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    Text(String),
    Reasoning(String),
    ToolCall(ToolCall),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Response {
    pub blocks: Vec<Block>,
    pub stop: StopReason,
    pub usage: Usage,
}

impl Response {
    pub fn has_tool_calls(&self) -> bool {
        self.blocks.iter().any(|b| matches!(b, Block::ToolCall(_)))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Start {
    Text,
    Reasoning,
    ToolCall { id: String, name: String },
}

/// One step of a response. Blocks never overlap: every `Start` is closed by
/// a `Stop` before the next `Start`, and `Delta` belongs to the open block. A stream ends with exactly one `Finish` or `Error`.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Start(Start),
    /// Text, reasoning text, or a fragment of a tool call's JSON arguments.
    Delta(String),
    Stop,
    Finish {
        stop: StopReason,
        usage: Usage,
    },
    Error {
        kind: String,
        message: String,
    },
}

/// Builds well-formed events for a decoder: opening a block closes the
/// previous one, and the stream ends exactly once.
#[derive(Default)]
pub struct Emitter {
    open: bool,
    finished: bool,
    out: Vec<Event>,
}

impl Emitter {
    pub fn start(&mut self, s: Start) {
        if self.finished {
            return;
        }
        self.stop();
        self.out.push(Event::Start(s));
        self.open = true;
    }

    pub fn delta(&mut self, d: &str) {
        if self.open && !d.is_empty() {
            self.out.push(Event::Delta(d.to_string()));
        }
    }

    pub fn stop(&mut self) {
        if self.open {
            self.out.push(Event::Stop);
            self.open = false;
        }
    }

    pub fn finish(&mut self, stop: StopReason, usage: Usage) {
        if !self.finished {
            self.stop();
            self.out.push(Event::Finish { stop, usage });
            self.finished = true;
        }
    }

    pub fn error(&mut self, kind: &str, message: &str) {
        if !self.finished {
            self.stop();
            self.out.push(Event::Error { kind: kind.to_string(), message: message.to_string() });
            self.finished = true;
        }
    }

    pub fn finished(&self) -> bool {
        self.finished
    }

    /// The upstream stream ended: a response that never completed is an error.
    pub fn end(&mut self) {
        self.error("api_error", "upstream stream ended before the response completed");
    }

    pub fn take(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.out)
    }
}

/// Assembles a complete response from events.
#[derive(Default)]
pub struct Collector {
    resp: Response,
    error: Option<(String, String)>,
}

impl Collector {
    pub fn push(&mut self, e: Event) {
        match e {
            Event::Start(Start::Text) => self.resp.blocks.push(Block::Text(String::new())),
            Event::Start(Start::Reasoning) => self.resp.blocks.push(Block::Reasoning(String::new())),
            Event::Start(Start::ToolCall { id, name }) => {
                self.resp.blocks.push(Block::ToolCall(ToolCall { id, name, arguments: String::new() }))
            }
            Event::Delta(d) => match self.resp.blocks.last_mut() {
                Some(Block::Text(t) | Block::Reasoning(t)) => t.push_str(&d),
                Some(Block::ToolCall(c)) => c.arguments.push_str(&d),
                None => {}
            },
            Event::Stop => {}
            Event::Finish { stop, usage } => {
                self.resp.stop = stop;
                self.resp.usage = usage;
            }
            Event::Error { kind, message } => self.error = Some((kind, message)),
        }
    }

    /// What was assembled, and the error the stream ended with, if any.
    pub fn into_parts(self) -> (Response, Option<(String, String)>) {
        (self.resp, self.error)
    }
}
