//! Carry recovery reports and primary failures across resource handoffs (`fabd/failures.py`).
//!
//! Gen3 source: `fabd/failures.py` at `4eb323f0e9` (100 lines).

use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnnotatedError {
    pub message: String, pub notes: Vec<String>,
    pub finalization_errors: Vec<AnnotatedError>, pub cause: Option<Box<AnnotatedError>>,
}

impl AnnotatedError {
    pub fn new(message: impl Into<String>) -> Self {
        Self { message: message.into(), notes: Vec::new(), finalization_errors: Vec::new(), cause: None }
    }

    pub fn with_cause(mut self, cause: AnnotatedError) -> Self { self.cause = Some(Box::new(cause)); self }

    pub fn annotate<I: IntoIterator<Item = S>, S: AsRef<str>>(&mut self, lines: I) {
        for line in lines {
            let s = line.as_ref();
            if !s.is_empty() && !self.notes.iter().any(|n| n == s) { self.notes.push(s.to_string()); }
        }
    }

    pub fn record_finalization_error(&mut self, secondary: AnnotatedError) {
        let label = format!("secondary finalization failure: {}", secondary.message);
        self.finalization_errors.push(secondary);
        self.annotate([label]);
    }

    pub fn describe(&self, override_msg: Option<&str>) -> String {
        let mut parts = vec![override_msg.unwrap_or(&self.message).to_string()];
        let mut stack = vec![self];
        while let Some(cur) = stack.pop() {
            for note in &cur.notes {
                if !parts.iter().any(|p| p == note) { parts.push(note.clone()); }
            }
            stack.extend(&cur.finalization_errors);
            if let Some(c) = cur.cause.as_deref() { stack.push(c); }
        }
        parts.join("\n")
    }
}

impl fmt::Display for AnnotatedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(&self.describe(None)) }
}
impl std::error::Error for AnnotatedError {}

type Finalizer = Box<dyn FnOnce() -> Result<(), AnnotatedError>>;

/// LIFO finalization keeping the first primary failure and recording secondary finalizer failures.
#[derive(Default)]
pub struct FailureStack { callbacks: Vec<Finalizer> }

impl FailureStack {
    pub fn new() -> Self { Self::default() }

    pub fn push<F: FnOnce() -> Result<(), AnnotatedError> + 'static>(&mut self, cb: F) {
        self.callbacks.push(Box::new(cb));
    }

    pub fn finish<T>(mut self, outcome: Result<T, AnnotatedError>) -> Result<T, AnnotatedError> {
        let mut primary = outcome.as_ref().err().cloned();
        while let Some(cb) = self.callbacks.pop() {
            if let Err(sec) = cb() {
                match &mut primary {
                    Some(p) => p.record_finalization_error(sec),
                    None => primary = Some(sec),
                }
            }
        }
        match primary { Some(err) => Err(err), None => outcome }
    }
}
