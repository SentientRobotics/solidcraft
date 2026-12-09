//! Private wire for the browser compute worker.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

use solidcraft_engine::forms_prototype::BrowserTransform;
use solidcraft_engine::forms_prototype::validation::BrowserCheck;
#[cfg(target_arch = "wasm32")]
use solidcraft_ui_egui::forms_prototype::BrowserPreview;

const MAGIC: &[u8; 4] = b"SCF1";
const HEADER: usize = 13;
const BOUNDS_REQUEST_LIMIT: usize = solidcraft_engine::io::MAX_DESIGN_BYTES;
const BOUNDS_REPLY_BYTES: usize = 6 * std::mem::size_of::<u64>();
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Ready,
    Check,
    Checked,
    Failed,
    Preview,
    Previewed,
    Transform,
    Transformed,
    Bounds,
    Bounded,
}
impl Kind {
    fn byte(self) -> u8 {
        match self {
            Self::Ready => 0,
            Self::Check => 1,
            Self::Checked => 2,
            Self::Failed => 3,
            Self::Preview => 4,
            Self::Previewed => 5,
            Self::Transform => 6,
            Self::Transformed => 7,
            Self::Bounds => 8,
            Self::Bounded => 9,
        }
    }

    fn max_payload(self) -> usize {
        match self {
            Self::Ready | Self::Failed => 0,
            Self::Check | Self::Checked => BrowserCheck::MAX_PAYLOAD,
            Self::Transform => BrowserTransform::MAX_REQUEST,
            Self::Transformed => BrowserTransform::MAX_REPLY,
            Self::Bounds => BOUNDS_REQUEST_LIMIT,
            Self::Bounded => BOUNDS_REPLY_BYTES,
            #[cfg(target_arch = "wasm32")]
            Self::Preview => BrowserPreview::MAX_REQUEST,
            #[cfg(target_arch = "wasm32")]
            Self::Previewed => BrowserPreview::MAX_REPLY,
            #[cfg(not(target_arch = "wasm32"))]
            Self::Preview | Self::Previewed => BrowserCheck::MAX_PAYLOAD,
        }
    }
}
pub fn frame(kind: Kind, id: u64, payload: &[u8]) -> Result<Vec<u8>, &'static str> {
    if payload.len() > kind.max_payload() || (kind == Kind::Bounded && payload.len() != BOUNDS_REPLY_BYTES) {
        return Err("Form CAD worker payload exceeds its transfer limit");
    }
    let mut bytes = Vec::with_capacity(HEADER + payload.len());
    bytes.extend(MAGIC);
    bytes.push(kind.byte());
    bytes.extend(id.to_le_bytes());
    bytes.extend_from_slice(payload);
    Ok(bytes)
}
pub fn read(bytes: &[u8]) -> Result<(Kind, u64, &[u8]), &'static str> {
    if !bytes.starts_with(MAGIC) {
        return Err("unsupported Form CAD worker protocol");
    }
    let (header, payload) = bytes.split_at_checked(HEADER).ok_or("incomplete Form CAD worker frame")?;
    let id = u64::from_le_bytes(header.get(5..).and_then(|value| value.try_into().ok()).ok_or("missing Form CAD worker job ID")?);
    let kind = match (header.get(4), id, payload.is_empty()) {
        (Some(0), 0, true) => Kind::Ready,
        (Some(1), 1.., false) => Kind::Check,
        (Some(2), 1.., false) => Kind::Checked,
        (Some(3), 0, true) => Kind::Failed,
        (Some(4), 1.., false) => Kind::Preview,
        (Some(5), 1.., false) => Kind::Previewed,
        (Some(6), 1.., false) => Kind::Transform,
        (Some(7), 1.., false) => Kind::Transformed,
        (Some(8), 1.., false) => Kind::Bounds,
        (Some(9), 1.., false) => Kind::Bounded,
        _ => return Err("invalid Form CAD worker frame"),
    };
    if payload.len() > kind.max_payload() || (kind == Kind::Bounded && payload.len() != BOUNDS_REPLY_BYTES) {
        return Err("Form CAD worker payload exceeds its transfer limit");
    }
    Ok((kind, id, payload))
}

#[cfg(target_arch = "wasm32")]
pub fn frame_bytes(value: wasm_bindgen::JsValue) -> Result<Vec<u8>, &'static str> {
    use wasm_bindgen::JsCast;
    let bytes: js_sys::Uint8Array = value.dyn_into().map_err(|_| "Form CAD worker frame must be bytes")?;
    let maximum = BOUNDS_REQUEST_LIMIT
        .max(BrowserPreview::MAX_REPLY)
        .max(BrowserTransform::MAX_REQUEST)
        .max(BrowserTransform::MAX_REPLY)
        .max(BrowserCheck::MAX_PAYLOAD);
    if bytes.length() as usize > HEADER + maximum {
        return Err("Form CAD worker frame exceeds its transfer limit");
    }
    Ok(bytes.to_vec())
}

/// Decode bounds returned by the worker before they can seed an exact bounds cache.
pub fn decode_bounds_reply(bytes: &[u8]) -> Result<[u64; 6], String> {
    if bytes.len() != BOUNDS_REPLY_BYTES {
        return Err("invalid exact bounds reply length".into());
    }
    let mut bounds = [0; 6];
    for (value, chunk) in bounds.iter_mut().zip(bytes.as_chunks::<8>().0) {
        *value = u64::from_le_bytes(*chunk);
    }
    let [x0, y0, z0, x1, y1, z1] = bounds.map(f64::from_bits);
    if ![x0, y0, z0, x1, y1, z1].into_iter().all(f64::is_finite) || x0 > x1 || y0 > y1 || z0 > z1 {
        return Err("invalid exact bounds reply".into());
    }
    Ok(bounds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direction_job_identity_and_size_are_checked() {
        let request = frame(Kind::Check, u64::MAX, b"exact source").unwrap();
        assert_eq!(read(&request), Ok((Kind::Check, u64::MAX, b"exact source".as_slice())));
        assert!(read(&request[..HEADER - 1]).is_err());
        assert!(read(&frame(Kind::Check, 0, b"exact source").unwrap()).is_err());
        assert!(frame(Kind::Ready, 0, b"unexpected payload").is_err());
        assert!(frame(Kind::Check, 1, &vec![0; BrowserCheck::MAX_PAYLOAD + 1]).is_err());
        let mut oversized = frame(Kind::Check, 1, b"request").unwrap();
        oversized.resize(HEADER + BrowserCheck::MAX_PAYLOAD + 1, 0);
        assert!(read(&oversized).is_err());
        let request = frame(Kind::Preview, 1, b"preview").unwrap();
        assert_eq!(read(&request), Ok((Kind::Preview, 1, b"preview".as_slice())));
    }

    #[test]
    fn bounds_request_and_reply_are_framed_and_validate_exact_values() {
        let native = b"native body";
        let request = frame(Kind::Bounds, 7, native).unwrap();
        assert_eq!(read(&request), Ok((Kind::Bounds, 7, native.as_slice())));
        assert!(read(&frame(Kind::Bounds, 0, native).unwrap()).is_err());

        let bounds = [-2.5_f64, -0.0, -1.0, 3.0, 5.0, 6.0];
        let payload: Vec<u8> = bounds.into_iter().flat_map(f64::to_le_bytes).collect();
        let reply = frame(Kind::Bounded, 7, &payload).unwrap();
        assert_eq!(read(&reply), Ok((Kind::Bounded, 7, payload.as_slice())));
        assert_eq!(decode_bounds_reply(&payload).unwrap(), bounds.map(f64::to_bits));
        assert!(frame(Kind::Bounded, 7, &payload[..8]).is_err());
        assert!(read(&reply[..reply.len() - 1]).is_err());

        for bad in [f64::NAN, 4.0] {
            let mut payload = payload.clone();
            payload[..8].copy_from_slice(&bad.to_le_bytes());
            assert!(decode_bounds_reply(&payload).is_err());
        }
    }

    #[test]
    fn transform_request_and_reply_have_bounded_distinct_wire_kinds() {
        for (kind, limit) in [(Kind::Transform, BrowserTransform::MAX_REQUEST), (Kind::Transformed, BrowserTransform::MAX_REPLY)] {
            let bytes = frame(kind, 27, b"qualified transform").unwrap();
            assert_eq!(read(&bytes), Ok((kind, 27, b"qualified transform".as_slice())));
            assert!(read(&frame(kind, 0, b"missing job identity").unwrap()).is_err());
            assert!(read(&frame(kind, 27, &[]).unwrap()).is_err());
            assert!(frame(kind, 27, &vec![0; limit + 1]).is_err());
            let mut oversized = bytes;
            oversized.resize(HEADER + limit + 1, 0);
            assert!(read(&oversized).is_err());
        }
    }
}
