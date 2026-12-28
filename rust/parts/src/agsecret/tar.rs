//! The part of a tar archive that the package reader needs: the names and the bytes of its files.

use std::io::{self, Read};

pub(super) struct Entry {
    pub name: String,
    /// The bytes of the data that are not read yet, and the padding after them.
    left: u64,
    padding: u64,
}

pub(super) struct Archive<R>(pub R);

fn bad<T>() -> io::Result<T> {
    Err(io::Error::new(io::ErrorKind::InvalidData, "archive/tar: invalid tar header"))
}

/// A text field ends at its first NUL.
fn text(field: &[u8]) -> String {
    String::from_utf8_lossy(field.split(|&c| c == 0).next().unwrap_or(field)).into_owned()
}

/// Octal, or base-256 for a number that the octal field cannot hold.
fn number(field: &[u8]) -> io::Result<u64> {
    if field.first().is_some_and(|c| c & 0x80 != 0) {
        return field.iter().enumerate().try_fold(0u64, |n, (i, &c)| {
            let c = if i == 0 { c & 0x7f } else { c };
            n.checked_mul(256).map(|n| n + u64::from(c)).map_or_else(bad, Ok)
        });
    }
    let digits = text(field);
    let digits = digits.trim_matches(' ');
    if digits.is_empty() { Ok(0) } else { u64::from_str_radix(digits, 8).or_else(|_| bad()) }
}

/// The `path` and `size` records of a PAX header: "<length> <key>=<value>\n".
fn pax(mut data: &[u8], name: &mut Option<String>, size: &mut Option<u64>) {
    while let Some(space) = data.iter().position(|&c| c == b' ') {
        let length = std::str::from_utf8(&data[..space]).ok().and_then(|n| n.parse::<usize>().ok());
        let Some(record) = length.and_then(|n| data.get(space + 1..n)) else { return };
        let record = String::from_utf8_lossy(record.strip_suffix(b"\n").unwrap_or(record));
        match record.split_once('=') {
            Some(("path", value)) => *name = Some(value.to_owned()),
            Some(("size", value)) => *size = value.parse().ok(),
            _ => {}
        }
        data = &data[length.unwrap_or(data.len())..];
    }
}

impl<R: Read> Archive<R> {
    /// The next file, or `None` at the end of the archive.
    pub(super) fn next(&mut self) -> io::Result<Option<Entry>> {
        let (mut long_name, mut long_size) = (None, None);
        loop {
            let mut header = [0; 512];
            self.0.read_exact(&mut header)?;
            if header.iter().all(|&c| c == 0) {
                return Ok(None);
            }
            let kind = header[156];
            let size = number(&header[124..136])?;
            // Links, devices and directories have no data, whatever their size says.
            let size = if (b'1'..=b'6').contains(&kind) { 0 } else { size };
            if matches!(kind, b'L' | b'K' | b'x' | b'g') {
                if size > 1 << 20 {
                    return bad();
                }
                let mut entry = Entry { name: String::new(), left: size, padding: padding(size) };
                let mut data = Vec::new();
                self.data(&mut entry, u64::MAX, &mut data)?;
                self.skip(entry)?;
                match kind {
                    b'L' => long_name = Some(text(&data)),
                    b'x' => pax(&data, &mut long_name, &mut long_size),
                    _ => {}
                }
                continue;
            }
            let mut name = text(&header[..100]);
            // The POSIX format splits a long name; the GNU format uses these bytes for other things.
            if &header[257..263] == b"ustar\0" && header[345] != 0 {
                name = format!("{}/{name}", text(&header[345..500]));
            }
            let size = long_size.unwrap_or(size);
            return Ok(Some(Entry { name: long_name.unwrap_or(name), left: size, padding: padding(size) }));
        }
    }

    /// Reads at most `limit` bytes of the entry.
    pub(super) fn data(&mut self, entry: &mut Entry, limit: u64, out: &mut Vec<u8>) -> io::Result<()> {
        let want = entry.left.min(limit);
        let got = (&mut self.0).take(want).read_to_end(out)? as u64;
        entry.left -= got;
        if got < want { Err(io::ErrorKind::UnexpectedEof.into()) } else { Ok(()) }
    }

    pub(super) fn skip(&mut self, entry: Entry) -> io::Result<()> {
        let want = entry.left.saturating_add(entry.padding);
        let got = io::copy(&mut (&mut self.0).take(want), &mut io::sink())?;
        if got < want { Err(io::ErrorKind::UnexpectedEof.into()) } else { Ok(()) }
    }
}

fn padding(size: u64) -> u64 {
    (512 - size % 512) % 512
}
