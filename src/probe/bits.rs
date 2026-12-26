//! Reads a stream of bits, for the parts of a file that are no whole bytes.

/// Reads `data` bit by bit, the highest of each byte first. Each read is `None` past its end.
pub(super) struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Bits<'a> {
    pub(super) fn of(data: &'a [u8]) -> Self {
        Bits { data, at: 0 }
    }

    /// The next `count` bits, 32 at the most, as a number.
    pub(super) fn take(&mut self, count: usize) -> Option<u32> {
        let mut value = 0;
        for at in self.at..self.at + count {
            let byte = self.data.get(at / 8)?;
            value = value << 1 | u32::from(byte >> (7 - at % 8) & 1);
        }
        self.at += count;
        Some(value)
    }

    pub(super) fn is_set(&mut self) -> Option<bool> {
        Some(self.take(1)? == 1)
    }

    pub(super) fn skip(&mut self, count: usize) -> Option<()> {
        self.at += count;
        (self.at <= self.data.len() * 8).then_some(())
    }

    /// Step over a field of `count` bits that is there only when the bit before it is set.
    pub(super) fn optional(&mut self, count: usize) -> Option<()> {
        let count = if self.is_set()? { count } else { 0 };
        self.skip(count)
    }

    /// The next number of a size of its own (Exp-Golomb, ITU-T H.265, 9.2): as many bits after its
    /// first 1 as there are zeros before that.
    pub(super) fn number(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.is_set()? {
            zeros += 1;
        }
        if zeros > 31 {
            return None;
        }
        Some((1 << zeros) - 1 + self.take(zeros)?)
    }

    /// Step over `count` such numbers.
    pub(super) fn numbers(&mut self, count: usize) -> Option<()> {
        for _ in 0..count {
            self.number()?;
        }
        Some(())
    }
}
