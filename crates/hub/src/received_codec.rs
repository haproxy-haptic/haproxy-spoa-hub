//! [`SpopCodec`] that records when each frame reached the hub.
//!
//! One socket read can bring in several pipelined frames, and the read loop
//! decodes them one by one as it gets to them. A frame's age has to count from
//! the read that brought in its last byte, not from when the loop decoded it,
//! or a frame that sat in the read buffer behind a backpressured loop would look
//! fresh.
//!
//! `Framed` calls the decoder right after every read that returned data, so the
//! decoder sees each read as new bytes at the end of its buffer and timestamps
//! them there.

use std::{collections::VecDeque, io, time::Instant};

use spop::{SpopFrame, codec::SpopCodec};
use tokio_util::{
    bytes::BytesMut,
    codec::{Decoder, Encoder},
};

/// A decoded frame and when its last byte was read off the socket.
pub struct Received {
    pub frame: Box<dyn SpopFrame>,
    pub at: Instant,
}

#[derive(Default)]
pub struct ReceivedCodec {
    inner: SpopCodec,
    /// Bytes the inner codec has taken out of the buffer since the start.
    consumed: u64,
    /// Bytes received since the start, as of the last decode call.
    received: u64,
    /// The stream offset each read ended at, with its time, for reads whose
    /// bytes have not all been decoded yet.
    reads: VecDeque<(u64, Instant)>,
}

impl ReceivedCodec {
    /// Hold the connection to the `max-frame-size` the handshake settled on.
    pub fn set_max_frame_size(&mut self, max_frame_size: u32) {
        self.inner.set_max_frame_size(max_frame_size);
    }

    /// When the read that ended at or after stream offset `end` happened. Reads
    /// that end at or before `end` are fully decoded and dropped.
    fn read_time(&mut self, end: u64) -> Instant {
        let at = self
            .reads
            .iter()
            .find(|(read_end, _)| *read_end >= end)
            .map_or_else(Instant::now, |(_, at)| *at);
        while self
            .reads
            .front()
            .is_some_and(|(read_end, _)| *read_end <= end)
        {
            self.reads.pop_front();
        }
        at
    }
}

impl Decoder for ReceivedCodec {
    type Item = Received;
    type Error = io::Error;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        let received = self.consumed + src.len() as u64;
        if received > self.received {
            self.received = received;
            self.reads.push_back((received, Instant::now()));
        }
        let before = src.len();
        let frame = self.inner.decode(src)?;
        self.consumed += (before - src.len()) as u64;
        Ok(frame.map(|frame| Received {
            frame,
            at: self.read_time(self.consumed),
        }))
    }
}

impl Encoder<Box<dyn SpopFrame>> for ReceivedCodec {
    type Error = io::Error;

    fn encode(&mut self, frame: Box<dyn SpopFrame>, dst: &mut BytesMut) -> Result<(), Self::Error> {
        self.inner.encode(frame, dst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A HAPROXY-DISCONNECT frame: type 2, flags FIN, stream 0, frame 0,
    /// `status-code` 0 and `message` "normal".
    fn disconnect_frame() -> Vec<u8> {
        let mut body = vec![2u8, 0, 0, 0, 1, 0, 0];
        body.push(11);
        body.extend_from_slice(b"status-code");
        body.extend_from_slice(&[3, 0]);
        body.push(7);
        body.extend_from_slice(b"message");
        body.extend_from_slice(&[8, 6]);
        body.extend_from_slice(b"normal");
        let mut frame = u32::try_from(body.len()).unwrap().to_be_bytes().to_vec();
        frame.extend_from_slice(&body);
        frame
    }

    /// Frames read together keep the time of their read even when they are
    /// decoded later, and a frame split across reads takes the time of the read
    /// that completed it.
    #[test]
    fn frames_take_the_time_of_the_read_that_completed_them() {
        let mut codec = ReceivedCodec::default();
        let frame = disconnect_frame();
        let mut buf = BytesMut::new();

        // One read brings in two frames and the first half of a third.
        buf.extend_from_slice(&frame);
        buf.extend_from_slice(&frame);
        buf.extend_from_slice(&frame[..5]);
        let first = codec.decode(&mut buf).unwrap().expect("first frame");
        std::thread::sleep(Duration::from_millis(20));
        let second = codec.decode(&mut buf).unwrap().expect("second frame");
        assert_eq!(second.at, first.at, "decoded later, read together");
        assert!(
            codec.decode(&mut buf).unwrap().is_none(),
            "third is incomplete"
        );

        // A later read completes the third frame.
        std::thread::sleep(Duration::from_millis(20));
        buf.extend_from_slice(&frame[5..]);
        let third = codec.decode(&mut buf).unwrap().expect("third frame");
        assert!(third.at >= first.at + Duration::from_millis(40));
        assert!(codec.reads.is_empty(), "fully decoded reads are dropped");
    }
}
