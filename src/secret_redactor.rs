//! Streaming redaction of known credentials, including overlapping matches.

use zeroize::Zeroize as _;

const PACK_CREDENTIAL_REDACTION: &[u8] = b"[REDACTED_PACK_CREDENTIAL]";

pub(crate) struct SecretByteRedactor {
    patterns: Vec<Vec<u8>>,
    pending: Vec<u8>,
    max_pattern_len: usize,
    covered: usize,
}

impl SecretByteRedactor {
    pub(crate) fn new(mut patterns: Vec<Vec<u8>>) -> Self {
        patterns.retain(|pattern| !pattern.is_empty());
        let max_pattern_len = patterns.iter().map(Vec::len).max().unwrap_or(0);
        Self {
            patterns,
            pending: Vec::new(),
            max_pattern_len,
            covered: 0,
        }
    }

    pub(crate) fn push<F: FnMut(&[u8])>(&mut self, bytes: &[u8], mut emit: F) {
        if self.patterns.is_empty() {
            emit(bytes);
            return;
        }
        self.pending.extend_from_slice(bytes);
        self.drain(false, &mut emit);
    }

    pub(crate) fn finish<F: FnMut(&[u8])>(&mut self, mut emit: F) {
        self.drain(true, &mut emit);
    }

    fn drain<F: FnMut(&[u8])>(&mut self, finish: bool, emit: &mut F) {
        let keep = if finish {
            0
        } else {
            self.max_pattern_len.saturating_sub(1)
        };
        let ready = self.pending.len().saturating_sub(keep);
        let mut clean_start = 0;
        for i in 0..ready {
            let matched = self
                .patterns
                .iter()
                .filter(|pattern| self.pending[i..].starts_with(pattern))
                .map(Vec::len)
                .max()
                .unwrap_or(0);
            if matched != 0 && self.covered == 0 {
                emit(&self.pending[clean_start..i]);
                emit(PACK_CREDENTIAL_REDACTION);
            }
            self.covered = self.covered.max(matched);
            if self.covered != 0 {
                self.covered -= 1;
                clean_start = i + 1;
            }
        }
        if clean_start < ready {
            emit(&self.pending[clean_start..ready]);
        }
        if ready != 0 {
            self.pending.copy_within(ready.., 0);
            let remaining = self.pending.len() - ready;
            self.pending[remaining..].zeroize();
            self.pending.truncate(remaining);
        }
    }
}

impl Drop for SecretByteRedactor {
    fn drop(&mut self) {
        self.patterns
            .iter_mut()
            .for_each(|pattern| pattern.zeroize());
        self.pending.zeroize();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlaps_extend_across_reads() {
        for chunk_size in 1..=10 {
            let mut redactor = SecretByteRedactor::new(
                [b"abc".to_vec(), b"bcdef".to_vec(), b"efg".to_vec()].to_vec(),
            );
            let mut output = Vec::new();
            for chunk in b"xabcdefgy".chunks(chunk_size) {
                redactor.push(chunk, |bytes| output.extend_from_slice(bytes));
            }
            redactor.finish(|bytes| output.extend_from_slice(bytes));
            assert_eq!(output, b"x[REDACTED_PACK_CREDENTIAL]y");
        }
    }
}
