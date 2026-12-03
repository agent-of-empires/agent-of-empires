//! Preserve terminal bytes while recognizing explicit clipboard gestures.

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Input {
    Bytes(Vec<u8>),
    Image(Vec<u8>),
}

#[derive(Default)]
pub(super) struct Decoder {
    pending: Vec<u8>,
    paste: bool,
}

impl Decoder {
    pub(super) fn push(&mut self, bytes: &[u8]) -> Vec<Input> {
        let mut output = Vec::new();
        for &byte in bytes {
            if self.pending.is_empty() {
                if byte == 0x1b {
                    self.pending.push(byte);
                } else if byte == 0x16 && !self.paste {
                    output.push(Input::Image(vec![byte]));
                } else {
                    append(&mut output, &[byte]);
                }
                continue;
            }
            self.pending.push(byte);
            let complete = (self.pending.len() == 2 && byte != b'[')
                || (self.pending.len() >= 3 && (b'@'..=b'~').contains(&byte))
                || self.pending.len() >= 64;
            if !complete {
                continue;
            }
            let sequence = std::mem::take(&mut self.pending);
            if sequence == b"\x1b[200~" {
                self.paste = true;
            }
            if sequence == b"\x1b[201~" {
                self.paste = false;
            }
            if !self.paste
                && matches!(
                    sequence.as_slice(),
                    b"\x1b[118;5u" | b"\x1b[118;5:1u" | b"\x1b[118;5:2u"
                )
            {
                output.push(Input::Image(sequence));
            } else {
                append(&mut output, &sequence);
            }
        }
        output
    }

    pub(super) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(super) fn flush(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }
}

fn append(output: &mut Vec<Input>, bytes: &[u8]) {
    if let Some(Input::Bytes(previous)) = output.last_mut() {
        previous.extend_from_slice(bytes);
    } else {
        output.push(Input::Bytes(bytes.to_vec()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_keys_are_not_taken_from_bracketed_paste() {
        let mut decoder = Decoder::default();
        assert_eq!(decoder.push(b"\x16"), vec![Input::Image(vec![0x16])]);
        assert_eq!(
            decoder.push(b"\x1b[200~literal\x16\x1b[201~"),
            vec![Input::Bytes(b"\x1b[200~literal\x16\x1b[201~".to_vec())]
        );
        assert_eq!(decoder.push(b"\x16"), vec![Input::Image(vec![0x16])]);
    }

    #[test]
    fn split_sequences_preserve_bytes_and_keyboard_release_is_not_a_paste() {
        let mut decoder = Decoder::default();
        assert!(decoder.push(b"\x1b[118;").is_empty());
        assert_eq!(
            decoder.push(b"5u"),
            vec![Input::Image(b"\x1b[118;5u".to_vec())]
        );
        assert_eq!(
            decoder.push(b"\x1b[118;5:3u"),
            vec![Input::Bytes(b"\x1b[118;5:3u".to_vec())]
        );
        assert!(decoder.push(b"\x1b[20").is_empty());
        assert_eq!(
            decoder.push(b"0~\x16"),
            vec![Input::Bytes(b"\x1b[200~\x16".to_vec())]
        );
        assert_eq!(
            decoder.push(b"\x1b[201~\x16"),
            vec![
                Input::Bytes(b"\x1b[201~".to_vec()),
                Input::Image(vec![0x16])
            ]
        );
        assert!(decoder.push(b"\x1b").is_empty());
        assert!(decoder.has_pending());
        assert_eq!(decoder.flush(), b"\x1b");
        assert_eq!(
            decoder.push(b"\x1b[A\xff"),
            vec![Input::Bytes(b"\x1b[A\xff".to_vec())]
        );
    }
}
