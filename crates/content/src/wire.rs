//! What a drawing helper and the app say to each other, over the helper's standard input and output.
//! All numbers are little-endian.
//!
//! * The helper starts with [`HELLO`].
//! * A request is the length of an SVG file (`u32`) and the file.
//! * A reply is a byte that says how it went. After 0 come the picture's own width and height (`f32`),
//!   the raster's (`u32`), the number of bytes of pixels (`u32`) and the pixels. After any other, which
//!   stands for a kind of error, come the length of a message (`u32`) and the message.
//!
//! The app believes nothing a helper says: every number is checked against what the app itself allows
//! before it's used, because a hostile file may have got the better of the helper.

use std::io::{self, Read, Write};

use crate::{limits, ContentError, RgbaImage, SvgImage};

/// Shows that the program started is a helper, and one that talks like this.
pub(crate) const HELLO: &[u8] = b"mdv-svg-helper 1\n";
const MAX_MESSAGE_BYTES: usize = 1024;

fn nonsense(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

fn number(r: &mut impl Read) -> io::Result<u32> {
    let mut b = [0; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

/// Exactly `len` bytes, which the caller has checked. Too little memory is an error, not the end.
fn bytes(r: &mut impl Read, len: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    out.try_reserve_exact(len)?;
    if r.take(len as u64).read_to_end(&mut out)? < len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(out)
}

pub(crate) fn read_hello(r: &mut impl Read) -> io::Result<()> {
    let mut b = [0; HELLO.len()];
    r.read_exact(&mut b)?;
    if b == HELLO { Ok(()) } else { Err(nonsense("not a helper")) }
}

pub(crate) fn write_request(w: &mut impl Write, svg: &[u8]) -> io::Result<()> {
    let len = u32::try_from(svg.len()).map_err(|_| nonsense("too long"))?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(svg)?;
    w.flush()
}

/// Waits for a request, and calls `begun` once one has started to arrive.
pub(crate) fn read_request(r: &mut impl Read, begun: impl FnOnce()) -> io::Result<Vec<u8>> {
    let len = number(r)? as usize;
    begun();
    if len > limits::MAX_SVG_IMAGE_BYTES {
        return Err(nonsense("request too long"));
    }
    bytes(r, len)
}

pub(crate) fn write_reply(w: &mut impl Write, reply: &Result<SvgImage, ContentError>) -> io::Result<()> {
    match reply {
        Ok(svg) => {
            w.write_all(&[0])?;
            w.write_all(&svg.width_px.to_le_bytes())?;
            w.write_all(&svg.height_px.to_le_bytes())?;
            w.write_all(&svg.image.width.to_le_bytes())?;
            w.write_all(&svg.image.height.to_le_bytes())?;
            w.write_all(&(svg.image.pixels.len() as u32).to_le_bytes())?;
            w.write_all(&svg.image.pixels)?;
        }
        Err(e) => {
            let (kind, message) = match e {
                ContentError::Parse(m) => (1u8, m.as_str()),
                ContentError::TooLarge(m) => (2, m.as_str()),
                ContentError::Timeout => (3, ""),
                ContentError::Busy => (4, ""),
                ContentError::Panic(m) => (5, m.as_str()),
                ContentError::Unsafe(m) => (6, m.as_str()),
                ContentError::Raster(m) => (7, m.as_str()),
            };
            let message = &message[..message.floor_char_boundary(MAX_MESSAGE_BYTES)];
            w.write_all(&[kind])?;
            w.write_all(&(message.len() as u32).to_le_bytes())?;
            w.write_all(message.as_bytes())?;
        }
    }
    w.flush()
}

pub(crate) fn read_reply(r: &mut impl Read) -> io::Result<Result<SvgImage, ContentError>> {
    let mut kind = [0];
    r.read_exact(&mut kind)?;
    if kind[0] != 0 {
        let len = number(r)? as usize;
        if len > MAX_MESSAGE_BYTES {
            return Err(nonsense("message too long"));
        }
        let message = String::from_utf8_lossy(&bytes(r, len)?).into_owned();
        return Ok(Err(match kind[0] {
            1 => ContentError::Parse(message),
            2 => ContentError::TooLarge(message),
            3 => ContentError::Timeout,
            4 => ContentError::Busy,
            5 => ContentError::Panic(message),
            6 => ContentError::Unsafe(message),
            7 => ContentError::Raster(message),
            _ => return Err(nonsense("unknown kind of reply")),
        }));
    }
    let side = |r: &mut _| -> io::Result<f32> {
        let v = f32::from_bits(number(r)?);
        if v > 0.0 && v <= limits::MAX_RASTER_PX as f32 { Ok(v) } else { Err(nonsense("impossible size")) }
    };
    let (width_px, height_px) = (side(r)?, side(r)?);
    let (width, height, len) = (number(r)?, number(r)?, number(r)?);
    if width == 0 || height == 0 || width > limits::MAX_RASTER_PX || height > limits::MAX_RASTER_PX {
        return Err(nonsense("impossible raster"));
    }
    let pixels = width as u64 * height as u64;
    // Each side is rounded up, which can take the product a little past the limit.
    if pixels > limits::MAX_SVG_IMAGE_PIXELS as u64 + width as u64 + height as u64 || len as u64 != pixels * 4 {
        return Err(nonsense("pixels don't fit the raster"));
    }
    Ok(Ok(SvgImage { width_px, height_px, image: RgbaImage { width, height, pixels: bytes(r, len as usize)? } }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture() -> SvgImage {
        SvgImage { width_px: 1.5, height_px: 1.0, image: RgbaImage { width: 3, height: 2, pixels: (0..24).collect() } }
    }

    fn written(reply: &Result<SvgImage, ContentError>) -> Vec<u8> {
        let mut out = Vec::new();
        write_reply(&mut out, reply).unwrap();
        out
    }

    /// A good reply with one of the numbers after the first byte replaced.
    fn with(field: usize, value: u32) -> Vec<u8> {
        let mut b = written(&Ok(picture()));
        b[1 + field * 4..][..4].copy_from_slice(&value.to_le_bytes());
        b
    }

    fn refused(b: &[u8]) -> io::ErrorKind {
        read_reply(&mut &b[..]).map(|_| ()).expect_err("believed").kind()
    }

    #[test]
    fn replies_arrive_as_they_were_sent() {
        let got = read_reply(&mut &written(&Ok(picture()))[..]).unwrap().unwrap();
        assert_eq!((got.width_px, got.height_px, got.image.width, got.image.height), (1.5, 1.0, 3, 2));
        assert_eq!(got.image.pixels, picture().image.pixels);
        let m = || "why".to_string();
        for e in [ContentError::Parse(m()), ContentError::TooLarge(m()), ContentError::Timeout, ContentError::Busy, ContentError::Panic(m()), ContentError::Unsafe(m()), ContentError::Raster(m())] {
            assert_eq!(read_reply(&mut &written(&Err(e.clone()))[..]).unwrap().unwrap_err(), e);
        }
        // A long message is cut, between characters.
        let long = written(&Err(ContentError::Raster("é".repeat(2_000) + "x")));
        assert!(long.len() <= 5 + MAX_MESSAGE_BYTES);
        assert_eq!(read_reply(&mut &long[..]).unwrap().unwrap_err(), ContentError::Raster("é".repeat(MAX_MESSAGE_BYTES / 2)));
    }

    #[test]
    fn a_reply_cut_short_anywhere_is_an_error() {
        for whole in [written(&Ok(picture())), written(&Err(ContentError::Raster("why".into())))] {
            for n in 0..whole.len() {
                assert_eq!(refused(&whole[..n]), io::ErrorKind::UnexpectedEof, "{n}");
            }
        }
    }

    #[test]
    fn a_reply_that_makes_no_sense_is_refused_before_memory_is_set_aside() {
        let bad = io::ErrorKind::InvalidData;
        for size in [f32::NAN, f32::INFINITY, -1.0, 0.0, 1e9] {
            assert_eq!(refused(&with(0, size.to_bits())), bad, "{size}");
            assert_eq!(refused(&with(1, size.to_bits())), bad, "{size}");
        }
        for side in [0, 4, limits::MAX_RASTER_PX + 1, u32::MAX] {
            assert_eq!(refused(&with(2, side)), bad, "{side}");
            assert_eq!(refused(&with(3, side)), bad, "{side}");
        }
        for len in [0, 23, 25, u32::MAX] {
            assert_eq!(refused(&with(4, len)), bad, "{len}");
        }
        // Consistent, but larger than any picture is drawn: 16,384 x 16,384 would be 1 GB.
        let mut huge = with(2, limits::MAX_RASTER_PX);
        huge[13..17].copy_from_slice(&limits::MAX_RASTER_PX.to_le_bytes());
        huge[17..21].copy_from_slice(&(limits::MAX_RASTER_PX * limits::MAX_RASTER_PX * 4 - 1).to_le_bytes());
        assert_eq!(refused(&huge), bad);
        assert_eq!(refused(&[9, 0, 0, 0, 0]), bad, "unknown kind");
        assert_eq!(refused(&[7, 255, 255, 255, 255]), bad, "a 4 GB message");
        assert!(read_hello(&mut &b"Usage: something else entirely"[..]).is_err());
    }

    #[test]
    fn requests_are_bounded_too() {
        let mut out = Vec::new();
        write_request(&mut out, b"<svg/>").unwrap();
        assert_eq!(read_request(&mut &out[..], || ()).unwrap(), b"<svg/>");
        assert!(read_request(&mut &out[..8], || ()).is_err());
        assert!(read_request(&mut &u32::MAX.to_le_bytes()[..], || ()).is_err());
    }
}
