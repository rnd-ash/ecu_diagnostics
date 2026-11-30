//! CANsub WebSocket frame format: HDLC framing with byte stuffing and a CRC32,
//! carrying one or more serialized CAN frames (6-byte timestamp, flags, 2- or
//! 4-byte ID, payload).
use crate::channel::{CanFrame, Packet};

const BOUNDARY: u8 = 0x7e;
const ESCAPE: u8 = 0x7d;

const FLAG_FDF: u8 = 0x80;
const FLAG_RTR: u8 = 0x40;
const FLAG_TX: u8 = 0x10;
const FLAG_ERROR_MASK: u8 = 0xe0;
const FLAG_ERROR: u8 = 0x20;
const ID_EXTENDED: u32 = 0x8000_0000;

/// Timestamp (6 bytes) and flags (1 byte).
const HEADER_SIZE: usize = 7;
/// Payload size at which a batch is closed, keeping an HDLC frame within one
/// Ethernet frame.
pub const MAX_BATCH_SIZE: usize = 1200;

const DLC_TO_LEN: [usize; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 12, 16, 20, 24, 32, 48, 64];

/// IEEE 802.3 CRC32 (as used by zlib).
fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// Serialize a classic CAN frame and append it to `out`. The device sets the
/// timestamp, so it is sent as zero. IDs above 0x7FF are sent as extended IDs.
pub fn encode_frame(frame: &CanFrame, out: &mut Vec<u8>) {
    let data = frame.get_data();
    out.extend_from_slice(&[0; 6]);
    out.push(data.len() as u8);
    let id = frame.get_address();
    if frame.is_extended() || id > 0x7ff {
        out.extend_from_slice(&((id & 0x1fff_ffff) | ID_EXTENDED).to_be_bytes());
    } else {
        out.extend_from_slice(&(id as u16).to_be_bytes());
    }
    out.extend_from_slice(data);
}

/// Wrap serialized frames in an HDLC frame: boundary, stuffed payload and
/// big-endian CRC32, boundary.
pub fn hdlc_encode(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 16);
    out.push(BOUNDARY);
    for &byte in payload.iter().chain(&crc32(payload).to_be_bytes()) {
        if byte == BOUNDARY || byte == ESCAPE {
            out.push(ESCAPE);
            out.push(byte ^ 0x20);
        } else {
            out.push(byte);
        }
    }
    out.push(BOUNDARY);
    out
}

/// Incremental decoder for the device-to-client byte stream. HDLC frames may
/// span several WebSocket messages.
#[derive(Default, Debug)]
pub struct Decoder {
    buffer: Vec<u8>,
}

impl Decoder {
    /// Decode all complete HDLC frames into classic CAN data frames. Frames
    /// with an invalid CRC are skipped, as are error frames, remote frames,
    /// CAN FD frames, transmit acknowledgements and incomplete records.
    pub fn decode(&mut self, data: &[u8], frames: &mut impl Extend<CanFrame>) {
        self.buffer.extend_from_slice(data);
        let mut consumed = 0;
        loop {
            let rest = &self.buffer[consumed..];
            let Some(start) = rest.iter().position(|&b| b == BOUNDARY) else {
                // Without a start boundary, the bytes cannot belong to a frame.
                consumed = self.buffer.len();
                break;
            };
            let Some(len) = rest[start + 1..].iter().position(|&b| b == BOUNDARY) else {
                consumed += start;
                break;
            };
            if let Some(payload) = unstuff(&rest[start + 1..start + 1 + len]) {
                decode_records(&payload, frames);
            }
            consumed += start + len + 2;
        }
        self.buffer.drain(..consumed);
    }
}

/// Remove the byte stuffing and check the CRC, returning the payload.
fn unstuff(body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(body.len());
    let mut bytes = body.iter();
    while let Some(&byte) = bytes.next() {
        out.push(if byte == ESCAPE {
            bytes.next()? ^ 0x20
        } else {
            byte
        });
    }
    let crc_start = out.len().checked_sub(4)?;
    let crc = u32::from_be_bytes(out[crc_start..].try_into().unwrap());
    out.truncate(crc_start);
    (crc32(&out) == crc).then_some(out)
}

fn decode_records(mut data: &[u8], frames: &mut impl Extend<CanFrame>) {
    while !data.is_empty() {
        let Some((size, frame)) = decode_record(data) else {
            log::warn!("CANsub: dropping malformed frame record");
            return;
        };
        frames.extend(frame);
        data = &data[size..];
    }
}

/// Decode one record, returning its size and the frame, if it is a received
/// classic data frame.
fn decode_record(data: &[u8]) -> Option<(usize, Option<CanFrame>)> {
    let flags = *data.get(HEADER_SIZE - 1)?;
    if flags & FLAG_ERROR_MASK == FLAG_ERROR {
        return Some((HEADER_SIZE, None));
    }
    let fd = flags & FLAG_FDF != 0;
    let remote = !fd && flags & FLAG_RTR != 0;
    let dlc = (flags & 0x0f) as usize;
    let extended = data.get(HEADER_SIZE)? & 0x80 != 0;
    let (id, offset) = if extended {
        let raw = u32::from_be_bytes(data.get(HEADER_SIZE..HEADER_SIZE + 4)?.try_into().ok()?);
        (raw & 0x1fff_ffff, HEADER_SIZE + 4)
    } else {
        let raw = u16::from_be_bytes(data.get(HEADER_SIZE..HEADER_SIZE + 2)?.try_into().ok()?);
        (raw as u32 & 0x7ff, HEADER_SIZE + 2)
    };
    let len = match (remote, fd) {
        (true, _) => 0,
        (false, true) => DLC_TO_LEN[dlc],
        (false, false) => dlc.min(8),
    };
    let payload = data.get(offset..offset + len)?;
    let frame =
        (!fd && !remote && flags & FLAG_TX == 0).then(|| CanFrame::new(id, payload, extended));
    Some((offset + len, frame))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Test vectors from the CANsub WebSocket API documentation.

    fn decode(chunks: &[&[u8]]) -> Vec<CanFrame> {
        let mut decoder = Decoder::default();
        let mut frames = Vec::new();
        for chunk in chunks {
            decoder.decode(chunk, &mut frames);
        }
        frames
    }

    #[test]
    fn decode_test_vectors() {
        // TV-02: extended ID
        let frames = decode(&[&[
            0x7e, 0x39, 0x5d, 0x18, 0x27, 0xc0, 0x00, 0x01, 0x9f, 0xff, 0xff, 0xff, 0x00, 0x82,
            0x83, 0x9f, 0x92, 0x7e,
        ]]);
        assert_eq!(frames, vec![CanFrame::new(0x1fff_ffff, &[0], true)]);

        // TV-10: one frame split over several messages
        let frames = decode(&[
            &[0x7e],
            &[0, 0, 0, 0, 0, 0],
            &[0x01],
            &[0x00, 0x01],
            &[0x00],
            &[0x42, 0x2d, 0x3e, 0x52],
            &[0x7e],
        ]);
        assert_eq!(frames, vec![CanFrame::new(1, &[0], false)]);

        // TV-15: the frame with the invalid CRC is skipped
        let frames = decode(&[&[
            0x7e, 0, 0, 0, 0, 0, 0, 0x01, 0x00, 0x01, 0x01, 0x35, 0x2a, 0x0e, 0xc4, 0x7e, 0x7e, 0,
            0, 0, 0, 0, 0, 0x01, 0x00, 0x02, 0x02, 0x00, 0x00, 0x00, 0x00, 0x7e, 0x7e, 0, 0, 0, 0,
            0, 0, 0x01, 0x00, 0x03, 0x03, 0xe9, 0x12, 0x0d, 0x6a, 0x7e,
        ]]);
        assert_eq!(
            frames,
            vec![CanFrame::new(1, &[1], false), CanFrame::new(3, &[3], false)]
        );

        // TV-04 (CAN FD), TV-08 (transmit acknowledgement): not received frames
        let frames = decode(&[
            &[
                0x7e, 0, 0, 0, 0, 0, 0, 0x81, 0x00, 0x01, 0x00, 0xaf, 0x74, 0x88, 0x69, 0x7e,
            ],
            &[
                0x7e, 0, 0, 0, 0, 0, 0, 0x11, 0x00, 0x01, 0x00, 0x12, 0x34, 0x69, 0xcd, 0x7e,
            ],
        ]);
        assert!(frames.is_empty());
    }

    #[test]
    fn encode_test_vector() {
        // TV-16: data bytes equal to the boundary and escape bytes are stuffed
        let frame = CanFrame::new(1, &[0x7e, 0x7e, 0x7e, 0x7e, 0x7d, 0x7d, 0x7d, 0x7d], false);
        let mut payload = Vec::new();
        encode_frame(&frame, &mut payload);
        let encoded = hdlc_encode(&payload);
        assert_eq!(
            encoded,
            [
                0x7e, 0, 0, 0, 0, 0, 0, 0x08, 0x00, 0x01, 0x7d, 0x5e, 0x7d, 0x5e, 0x7d, 0x5e, 0x7d,
                0x5e, 0x7d, 0x5d, 0x7d, 0x5d, 0x7d, 0x5d, 0x7d, 0x5d, 0x67, 0x49, 0x97, 0x08, 0x7e
            ]
        );
        assert_eq!(decode(&[&encoded]), vec![frame]);
    }
}
