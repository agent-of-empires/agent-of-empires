pub(super) struct Rng(u64);

impl Rng {
    pub(super) fn new(seed: u64) -> Self {
        assert_ne!(seed, 0);
        Self(seed)
    }

    pub(super) fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub(super) fn stream(&mut self) -> Vec<u8> {
        const PARTS: &[&[u8]] = &[
            b"plain text ",
            "é漢🦀".as_bytes(),
            "a\u{301}❤\u{fe0f}".as_bytes(),
            "a\u{e0100}\u{e0101}".as_bytes(),
            b"\r\n\t\x08",
            b"\x1b]8;;https://a.example/\x1b\\",
            b"\x1b]8;id=x;https://b.example/\x07",
            b"\x1b]8;;\x1b\\",
            b"\x1b]8;missing\x07",
            b"\x1b]8;;javascript:alert(1)\x07",
            b"\x1b]8;;https://bad.example/\xff\x07",
            b"\x1b]52;c;aGVsbG8=\x07",
            b"\x1b]52;;aGk\x1b\\",
            b"\x1b]52;c;?\x07",
            b"\x1b]52;c;====\x07",
            b"\x1b]52;c;bad!\x1b\\",
            b"\x1bPtmux;\x1b\x1b]52;c;eA==\x1b\x1b\\\x1b\\",
            b"\x1b[?2026h",
            b"\x1b[?25;2026l",
            b"\x1b[?20260h",
            b"\x1b[?2026;999999999999999999999999999999999h",
            b"\x1b[31mred\x1b[0m",
            b"\x1b[2J\x1b[H",
            b"\x1b[2;3H\x1b[P\x1b[@",
            b"\x1b[?1049halt\x1b[?1049l",
            b"\x1b[?47hother\x1b[?47l",
            b"\x1b[?1h\x1b[?25l\x1b[?2004h",
            b"\x1bc",
            b"\x1b\\\x07\x18\x1a",
            b"\xff\xfe\xc0\xaf\xed\xa0\x80",
            b"\x1b]8;;https://unfinished.example/",
            b"\x1b]52;c;aGVs",
            b"\x1b[?2026",
            b"\xf0\x9f",
        ];
        let len = 64 + (self.next() % 193) as usize;
        let mut bytes = Vec::with_capacity(len);
        while bytes.len() < len {
            if self.next() % 5 == 0 {
                bytes.push(self.next() as u8);
            } else {
                let part = PARTS[(self.next() % PARTS.len() as u64) as usize];
                bytes.extend_from_slice(&part[..part.len().min(len - bytes.len())]);
            }
        }
        bytes
    }

    pub(super) fn chunk_len(&mut self, remaining: usize) -> usize {
        assert_ne!(remaining, 0);
        1 + (self.next() % remaining.min(23) as u64) as usize
    }
}
