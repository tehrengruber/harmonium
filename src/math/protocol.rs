//! Between the app and `harmonium-math`, the process that typesets the
//! LaTeX math in threads, so that a formula that spins, recurses or exhausts
//! memory ends that process and not the app.
//!
//! One [`Request`] at a time goes in on stdin; its answer comes out on
//! stdout: a status, and on success the formula's size, its baseline and its
//! pixels, BGRA with straight alpha and rows packed, which is what gpui
//! draws. Little-endian throughout.
//!
//! The formula is an agent's, so the app treats the typesetter as
//! compromised by it: nothing it says reaches the app unchecked.
//!
//! Self-contained — std only — so that both sides compile this one file: the
//! app as `math::protocol`, `harmonium-math` with
//! `#[path = "../../math/protocol.rs"] mod protocol;`.

// Each side uses its own half.
#![allow(dead_code)]

use std::io::{self, Read, Write};
use std::ops::RangeInclusive;

/// Longer formulas are shown as their source.
pub const MAX_TEX_BYTES: usize = 4096;

/// The font sizes, in pixels, a formula is typeset at.
pub const SIZE_PX: RangeInclusive<f32> = 4.0..=256.0;

/// The largest a formula is drawn, a side.
pub const MAX_SIDE: u32 = 4096;

/// The most pixels a formula is drawn with: 16 MiB of them.
pub const MAX_PIXELS: u32 = 4 << 20;

/// A formula to typeset: `tex`, the LaTeX between the dollars, at `size`
/// pixels in `rgba`. `display` for one on a line of its own (`$$…$$`).
#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    pub tex: String,
    pub display: bool,
    pub size: f32,
    pub rgba: [u8; 4],
}

impl Request {
    pub fn fits(&self) -> bool {
        self.tex.len() <= MAX_TEX_BYTES && SIZE_PX.contains(&self.size)
    }
}

/// A typeset formula: `width`×`height` pixels, its baseline `baseline`
/// pixels from the top.
#[derive(Clone, Debug, PartialEq)]
pub struct Typeset {
    pub width: u32,
    pub height: u32,
    pub baseline: f32,
    pub bgra: Vec<u8>,
}

/// Whether a formula of `width`×`height` pixels is drawn at all.
pub fn fits(width: u32, height: u32) -> bool {
    (1..=MAX_SIDE).contains(&width)
        && (1..=MAX_SIDE).contains(&height)
        && u64::from(width) * u64::from(height) <= u64::from(MAX_PIXELS)
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

fn read_u8(input: &mut impl Read) -> io::Result<u8> {
    let mut byte = [0];
    input.read_exact(&mut byte)?;
    Ok(byte[0])
}

fn read_u32(input: &mut impl Read) -> io::Result<u32> {
    let mut bytes = [0; 4];
    input.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_f32(input: &mut impl Read) -> io::Result<f32> {
    Ok(f32::from_bits(read_u32(input)?))
}

pub fn write_request(output: &mut impl Write, request: &Request) -> io::Result<()> {
    output.write_all(&[u8::from(request.display)])?;
    output.write_all(&request.size.to_le_bytes())?;
    output.write_all(&request.rgba)?;
    output.write_all(&(request.tex.len() as u32).to_le_bytes())?;
    output.write_all(request.tex.as_bytes())?;
    output.flush()
}

/// The next request; `None` once the app has hung up.
pub fn read_request(input: &mut impl Read) -> io::Result<Option<Request>> {
    let display = match read_u8(input) {
        Ok(display) => display != 0,
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    };
    let size = read_f32(input)?;
    let mut rgba = [0; 4];
    input.read_exact(&mut rgba)?;
    let length = read_u32(input)? as usize;
    if length > MAX_TEX_BYTES {
        return Err(invalid("the formula is too long"));
    }
    let mut tex = vec![0; length];
    input.read_exact(&mut tex)?;
    let tex = String::from_utf8(tex).map_err(|_| invalid("the formula is not UTF-8"))?;
    let request = Request {
        tex,
        display,
        size,
        rgba,
    };
    if !request.fits() {
        return Err(invalid("a size out of range"));
    }
    Ok(Some(request))
}

/// The formula, or `None` for one that could not be typeset.
pub fn write_typeset(output: &mut impl Write, typeset: Option<&Typeset>) -> io::Result<()> {
    match typeset {
        Some(typeset) => {
            output.write_all(&[0])?;
            output.write_all(&typeset.width.to_le_bytes())?;
            output.write_all(&typeset.height.to_le_bytes())?;
            output.write_all(&typeset.baseline.to_le_bytes())?;
            output.write_all(&typeset.bgra)?;
        }
        None => output.write_all(&[1])?,
    }
    output.flush()
}

pub fn read_typeset(input: &mut impl Read) -> io::Result<Option<Typeset>> {
    match read_u8(input)? {
        0 => {}
        1 => return Ok(None),
        _ => return Err(invalid("an unknown status")),
    }
    let width = read_u32(input)?;
    let height = read_u32(input)?;
    let baseline = read_f32(input)?;
    if !fits(width, height) {
        return Err(invalid("a size out of range"));
    }
    if !(0.0..=height as f32).contains(&baseline) {
        return Err(invalid("a baseline outside the formula"));
    }
    let mut bgra = vec![0; width as usize * height as usize * 4];
    input.read_exact(&mut bgra)?;
    Ok(Some(Typeset {
        width,
        height,
        baseline,
        bgra,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(tex: &str) -> Request {
        Request {
            tex: tex.into(),
            display: true,
            size: 16.,
            rgba: [1, 2, 3, 255],
        }
    }

    #[test]
    fn requests_round_trip_and_are_checked() {
        let mut out = Vec::new();
        write_request(&mut out, &request(r"\frac{a}{b}")).unwrap();
        assert_eq!(
            read_request(&mut out.as_slice()).unwrap(),
            Some(request(r"\frac{a}{b}"))
        );
        assert_eq!(read_request(&mut [].as_slice()).unwrap(), None);

        for bad in [
            request(&"x".repeat(MAX_TEX_BYTES + 1)),
            Request {
                size: f32::NAN,
                ..request("x")
            },
            Request {
                size: 1e6,
                ..request("x")
            },
        ] {
            let mut out = Vec::new();
            write_request(&mut out, &bad).unwrap();
            assert!(read_request(&mut out.as_slice()).is_err());
        }
    }

    #[test]
    fn what_the_typesetter_says_is_checked() {
        let typeset = Typeset {
            width: 2,
            height: 3,
            baseline: 2.5,
            bgra: vec![7; 24],
        };
        let mut out = Vec::new();
        write_typeset(&mut out, Some(&typeset)).unwrap();
        assert_eq!(
            read_typeset(&mut out.as_slice()).unwrap(),
            Some(typeset.clone())
        );

        let mut out = Vec::new();
        write_typeset(&mut out, None).unwrap();
        assert_eq!(read_typeset(&mut out.as_slice()).unwrap(), None);

        for bad in [
            Typeset {
                width: 0,
                ..typeset.clone()
            },
            Typeset {
                width: MAX_SIDE + 1,
                ..typeset.clone()
            },
            Typeset {
                width: MAX_SIDE,
                height: MAX_SIDE,
                ..typeset.clone()
            },
            Typeset {
                baseline: 4.,
                ..typeset.clone()
            },
            Typeset {
                baseline: f32::NAN,
                ..typeset.clone()
            },
        ] {
            let mut out = Vec::new();
            write_typeset(&mut out, Some(&bad)).unwrap();
            assert!(read_typeset(&mut out.as_slice()).is_err(), "{bad:?}");
        }
        assert!(read_typeset(&mut [9u8].as_slice()).is_err());
        // Pixels cut short.
        let mut out = Vec::new();
        write_typeset(&mut out, Some(&typeset)).unwrap();
        out.truncate(out.len() - 1);
        assert!(read_typeset(&mut out.as_slice()).is_err());
    }
}
