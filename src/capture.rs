//! Count all transferred stdout, including progress records consumed by the host.
use crate::{Bytes, RunError, protocol};
pub(crate) type Progress<'a> = &'a (dyn Fn(&str) + Send + Sync);

pub(crate) struct Capture<'a> {
    progress: Option<Progress<'a>>,
    remaining: Option<usize>,
    bytes: Vec<u8>,
    line: usize,
}

impl<'a> Capture<'a> {
    pub(crate) fn new(limit: Bytes, progress: Option<Progress<'a>>) -> Self {
        Self {
            remaining: Some(limit.get()),
            progress,
            bytes: Vec::new(),
            line: 0,
        }
    }

    pub(crate) fn push(&mut self, chunk: &[u8]) {
        let Some(remaining) = self.remaining else {
            return;
        };
        let count = chunk.len().min(remaining);
        self.remaining = remaining.checked_sub(chunk.len());
        for fragment in chunk[..count].split_inclusive(|b| *b == b'\n') {
            self.bytes.extend_from_slice(fragment);
            if fragment.ends_with(b"\n") {
                self.end_line();
            }
        }
    }

    fn end_line(&mut self) {
        let line = &self.bytes[self.line..];
        if let Some(notify) = self.progress {
            if line.trim_ascii() == protocol::STARTED.as_bytes() {
                notify("Running image command");
                self.bytes.truncate(self.line);
            } else if let Some(payload) = line.strip_prefix(protocol::PROGRESS.as_bytes())
                && let Ok(message) = std::str::from_utf8(payload.trim_ascii_end())
            {
                notify(&format!("Workload progress {message}"));
                self.bytes.truncate(self.line);
            }
        }
        self.line = self.bytes.len();
    }

    pub(crate) fn finish(mut self) -> Result<Vec<u8>, RunError> {
        if self.remaining.is_none() {
            return Err(RunError::Output(anyhow::anyhow!(
                "sandbox output exceeded its transfer limit"
            )));
        }
        self.end_line();
        Ok(self.bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn transfer_limit_and_progress_are_independent_of_chunk_boundaries() {
        let body = b"first\nPLAYLET_PROGRESS halfway\nend";
        for split in 0..=body.len() {
            for limit in [body.len() - 1, body.len()] {
                check_split(body, split, limit);
            }
        }
    }

    fn check_split(body: &[u8], split: usize, limit: usize) {
        let messages = Mutex::new(Vec::new());
        let observe = |s: &str| messages.lock().unwrap().push(s.to_owned());
        let mut capture = Capture::new(Bytes::new(limit), Some(&observe));
        capture.push(&body[..split]);
        capture.push(&body[split..]);
        let result = capture.finish();
        if limit == body.len() {
            assert_eq!(result.unwrap(), b"first\nend");
        } else {
            assert!(matches!(result, Err(RunError::Output(_))));
        }
        assert_eq!(*messages.lock().unwrap(), ["Workload progress halfway"]);
    }
}
