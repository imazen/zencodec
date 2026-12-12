//! Packet-paced HTTP response bodies for deterministic codec tests.
//!
//! A schedule describes when contiguous body bytes become readable on one
//! connection. Use virtual time for conformance, or replay the same deadlines
//! with a caller-owned clock for wall-time benchmarks.
//!
//! ```
//! use std::{io::Read, num::NonZeroU64, time::Duration};
//! use zencodec_testkit::http::{Connection, HttpProfile, HttpVersion};
//!
//! let rtt = Duration::from_millis(60);
//! let profile = HttpProfile::new(HttpVersion::Http3, rtt, NonZeroU64::new(1_250_000).unwrap())
//!     .with_connection(Connection::Cold);
//! let encoded = [42; 4_096];
//! let schedule = profile.schedule(&[encoded.len()]).unwrap();
//! let mut now = Duration::ZERO;
//! let mut reader = schedule.reader(0, &encoded, |deadline| {
//!     now = deadline;
//!     Ok(())
//! }).unwrap();
//! let mut received = Vec::new();
//! reader.read_to_end(&mut received).unwrap();
//! drop(reader);
//! assert_eq!(received, encoded);
//! assert!(now > rtt * 2);
//! ```

use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Read};
use std::num::NonZeroU64;
use std::ops::Range;
use std::time::Duration;

use whereat::{At, at};

const HTTP2_DATA_BYTES: usize = 16_384;
const INITIAL_WINDOW_PACKETS: usize = 10;

/// HTTP version and underlying ordering model.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum HttpVersion {
    /// Sequential responses over one TCP connection.
    Http1,
    /// Round-robin DATA frames over one ordered TCP byte stream.
    Http2,
    /// Round-robin QUIC datagrams with in-order delivery per response.
    Http3,
}

/// Connection state when requests are issued.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum Connection {
    /// Established connection with sufficient congestion window.
    #[default]
    Reused,
    /// TCP plus TLS 1.3 for HTTP/1.1 and HTTP/2, QUIC for HTTP/3.
    Cold,
    /// Accepted TLS or QUIC 0-RTT on a new connection with a cached session.
    Resumed,
}

/// Timing and packet sizes for one simulated HTTP connection.
///
/// The link rate counts IP packet bytes. Defaults describe a 1500-byte IPv4
/// TCP path with 64 bytes reserved for headers and framing, or a conservative
/// 1280-byte IPv6 QUIC path with 80 bytes reserved. These sizes are modeling
/// inputs. Actual framing and headers vary by connection and by packet.
///
/// Response bodies are ready at the server together. HTTP/2 rotates after
/// 16 KiB of body data, and HTTP/3 rotates after each datagram, with one
/// response per packet. New connections get an initial ten-packet flight
/// that doubles per RTT. The model omits server work, ACK traffic, flow
/// control, TLS record buffering, and dynamic congestion and loss recovery.
/// Supply arrival delays to model observed jitter, reordering or recovery
/// gaps. The reader exposes the resulting ordered body bytes.
#[derive(Clone, Copy, Debug)]
pub struct HttpProfile {
    version: HttpVersion,
    rtt: Duration,
    bytes_per_second: NonZeroU64,
    connection: Connection,
    packet_bytes: u16,
    overhead_bytes: u16,
}

impl HttpProfile {
    /// Construct a reused-connection profile at the given RTT and link rate.
    pub const fn new(version: HttpVersion, rtt: Duration, bytes_per_second: NonZeroU64) -> Self {
        let (packet_bytes, overhead_bytes) = match version {
            HttpVersion::Http1 | HttpVersion::Http2 => (1500, 64),
            HttpVersion::Http3 => (1280, 80),
        };
        Self {
            version,
            rtt,
            bytes_per_second,
            connection: Connection::Reused,
            packet_bytes,
            overhead_bytes,
        }
    }

    /// Select the connection start condition and initial flight behavior.
    pub const fn with_connection(mut self, connection: Connection) -> Self {
        self.connection = connection;
        self
    }

    /// Set the maximum IP packet size and the reserved bytes in each packet.
    pub fn with_packet_size(
        mut self,
        packet_bytes: u16,
        overhead_bytes: u16,
    ) -> Result<Self, At<HttpScheduleError>> {
        if packet_bytes <= overhead_bytes {
            return Err(at!(HttpScheduleError::InvalidPacketSize));
        }
        self.packet_bytes = packet_bytes;
        self.overhead_bytes = overhead_bytes;
        Ok(self)
    }

    /// Schedule responses without packet impairments.
    ///
    /// Response indices follow the order of `body_lengths`. Deadlines are
    /// relative to the start of the requests, including one request RTT.
    pub fn schedule(&self, body_lengths: &[usize]) -> Result<HttpSchedule, At<HttpScheduleError>> {
        self.schedule_with_delay(body_lengths, |_, _| Duration::ZERO)
    }

    /// Schedule responses with a scripted extra arrival delay per packet.
    ///
    /// The callback receives the response index and the body's byte offset
    /// in packet send order. Return zero for ordinary packets. A delay may
    /// represent reordering or the time until lost bytes were recovered. It
    /// changes arrival and ordered delivery, without charging retransmitted
    /// bytes against the link or changing the congestion window.
    pub fn schedule_with_delay(
        &self,
        body_lengths: &[usize],
        mut extra_delay: impl FnMut(usize, usize) -> Duration,
    ) -> Result<HttpSchedule, At<HttpScheduleError>> {
        let origin = self
            .rtt
            .checked_mul(match (self.connection, self.version) {
                (Connection::Reused, _) => 1,
                (Connection::Resumed, HttpVersion::Http3) => 1,
                (Connection::Resumed, _) => 2,
                (Connection::Cold, HttpVersion::Http3) => 2,
                (Connection::Cold, _) => 3,
            })
            .ok_or_else(|| at!(HttpScheduleError::TimeOverflow))?;
        let packet_body = usize::from(self.packet_bytes - self.overhead_bytes);
        let packet_count = body_lengths
            .iter()
            .try_fold(0usize, |total, &length| {
                let count = if self.version == HttpVersion::Http2 {
                    let whole_frames = length / HTTP2_DATA_BYTES;
                    let tail = length % HTTP2_DATA_BYTES;
                    whole_frames * HTTP2_DATA_BYTES.div_ceil(packet_body)
                        + tail.div_ceil(packet_body)
                } else {
                    length.div_ceil(packet_body)
                };
                total.checked_add(count)
            })
            .ok_or_else(|| at!(HttpScheduleError::Allocation))?;
        let mut deliveries = Vec::new();
        deliveries
            .try_reserve_exact(packet_count)
            .map_err(|_| at!(HttpScheduleError::Allocation))?;
        let mut active = VecDeque::new();
        active
            .try_reserve(body_lengths.len())
            .map_err(|_| at!(HttpScheduleError::Allocation))?;
        active.extend(
            body_lengths
                .iter()
                .copied()
                .enumerate()
                .filter(|&(_, len)| len != 0)
                .map(|(index, len)| Response {
                    index,
                    offset: 0,
                    len,
                    ready: Duration::ZERO,
                }),
        );

        let mut clock = SendClock {
            elapsed: origin,
            flight_start: origin,
            in_flight: 0,
            window: INITIAL_WINDOW_PACKETS,
        };
        let mut tcp_ready = Duration::ZERO;
        while let Some(mut response) = active.pop_front() {
            let turn_bytes = match self.version {
                HttpVersion::Http1 => response.len,
                HttpVersion::Http2 => HTTP2_DATA_BYTES,
                HttpVersion::Http3 => packet_body,
            };
            let turn_end = response.offset + turn_bytes.min(response.len - response.offset);
            let ready = match self.version {
                HttpVersion::Http1 | HttpVersion::Http2 => &mut tcp_ready,
                HttpVersion::Http3 => &mut response.ready,
            };
            while response.offset < turn_end {
                let payload = packet_body.min(turn_end - response.offset);
                let wire_bytes = payload as u64 + u64::from(self.overhead_bytes);
                let arrival = clock
                    .send(self, wire_bytes)?
                    .checked_add(extra_delay(response.index, response.offset))
                    .ok_or_else(|| at!(HttpScheduleError::TimeOverflow))?;
                *ready = (*ready).max(arrival);
                deliveries.push(BodyDelivery {
                    at: *ready,
                    response: response.index,
                    start: response.offset,
                    end: response.offset + payload,
                    sequence: deliveries.len(),
                });
                response.offset += payload;
            }
            if response.offset < response.len {
                active.push_back(response);
            }
        }
        deliveries.sort_unstable_by_key(|delivery| (delivery.at, delivery.sequence));
        Ok(HttpSchedule {
            response_count: body_lengths.len(),
            deliveries,
        })
    }
}

struct Response {
    index: usize,
    offset: usize,
    len: usize,
    ready: Duration,
}

struct SendClock {
    elapsed: Duration,
    flight_start: Duration,
    in_flight: usize,
    window: usize,
}

impl SendClock {
    fn send(
        &mut self,
        profile: &HttpProfile,
        wire_bytes: u64,
    ) -> Result<Duration, At<HttpScheduleError>> {
        if profile.connection != Connection::Reused {
            if self.in_flight == self.window {
                let next_flight = self
                    .flight_start
                    .checked_add(profile.rtt)
                    .ok_or_else(|| at!(HttpScheduleError::TimeOverflow))?;
                self.elapsed = self.elapsed.max(next_flight);
                self.flight_start = self.elapsed;
                self.window = self.window.saturating_mul(2);
                self.in_flight = 0;
            }
            self.in_flight += 1;
        }
        let nanos = (wire_bytes * 1_000_000_000).div_ceil(profile.bytes_per_second.get());
        self.elapsed = self
            .elapsed
            .checked_add(Duration::from_nanos(nanos))
            .ok_or_else(|| at!(HttpScheduleError::TimeOverflow))?;
        Ok(self.elapsed)
    }
}

/// Body bytes made readable at one simulated deadline.
#[derive(Clone, Copy, Debug)]
pub struct BodyDelivery {
    at: Duration,
    response: usize,
    start: usize,
    end: usize,
    sequence: usize,
}

impl BodyDelivery {
    /// Time since request start.
    pub const fn at(&self) -> Duration {
        self.at
    }

    /// Zero-based response index.
    pub const fn response(&self) -> usize {
        self.response
    }

    /// In-order byte range in the response body.
    pub const fn range(&self) -> Range<usize> {
        self.start..self.end
    }
}

/// Reusable body delivery schedule for one connection.
#[derive(Debug)]
pub struct HttpSchedule {
    response_count: usize,
    deliveries: Vec<BodyDelivery>,
}

impl HttpSchedule {
    /// Deliveries sorted by deadline, with ties in send order.
    pub fn deliveries(&self) -> &[BodyDelivery] {
        &self.deliveries
    }

    /// Replay one body with a synchronous sequential input driver.
    ///
    /// `wait_until` receives an absolute deadline relative to request start.
    /// Advance a virtual clock in tests, or wait on a shared monotonic clock
    /// in a benchmark. The reader merges ranges with the same deadline.
    /// Small reads retain the remainder of the delivered range. A non-empty
    /// read returns zero only after the full body is read.
    pub fn reader<'a>(
        &'a self,
        response: usize,
        bytes: &'a [u8],
        wait_until: impl FnMut(Duration) -> io::Result<()> + 'a,
    ) -> Result<impl Read + 'a, At<HttpScheduleError>> {
        if response >= self.response_count {
            return Err(at!(HttpScheduleError::UnknownResponse));
        }
        let deliveries = self
            .deliveries
            .iter()
            .filter(move |event| event.response == response);
        if deliveries.clone().next_back().map_or(0, |event| event.end) != bytes.len() {
            return Err(at!(HttpScheduleError::BodyLengthMismatch));
        }
        Ok(BodyReader {
            deliveries: deliveries.peekable(),
            bytes,
            wait_until,
            read: 0,
            available: 0,
        })
    }
}

struct BodyReader<'a, I: Iterator<Item = &'a BodyDelivery>, W> {
    deliveries: std::iter::Peekable<I>,
    bytes: &'a [u8],
    wait_until: W,
    read: usize,
    available: usize,
}

impl<'a, I, W> Read for BodyReader<'a, I, W>
where
    I: Iterator<Item = &'a BodyDelivery>,
    W: FnMut(Duration) -> io::Result<()>,
{
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.read == self.bytes.len() {
            return Ok(0);
        }
        if self.read == self.available {
            let at = self.deliveries.peek().expect("validated body schedule").at;
            (self.wait_until)(at)?;
            while self.deliveries.peek().is_some_and(|event| event.at == at) {
                self.available = self.deliveries.next().expect("peeked delivery").end;
            }
        }
        let count = buf.len().min(self.available - self.read);
        let end = self.read + count;
        buf[..count].copy_from_slice(&self.bytes[self.read..end]);
        self.read = end;
        Ok(count)
    }
}

/// Invalid or unrepresentable HTTP delivery schedule.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum HttpScheduleError {
    /// Packet overhead leaves no room for body bytes.
    InvalidPacketSize,
    /// Modeled deadline exceeds the range of `Duration`.
    TimeOverflow,
    /// Schedule storage could not be reserved.
    Allocation,
    /// Response index was absent from the schedule.
    UnknownResponse,
    /// Supplied bytes do not have the scheduled response length.
    BodyLengthMismatch,
}

impl fmt::Display for HttpScheduleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidPacketSize => "packet overhead leaves no body payload",
            Self::TimeOverflow => "HTTP delivery deadline exceeds Duration",
            Self::Allocation => "could not allocate the HTTP delivery schedule",
            Self::UnknownResponse => "response is absent from the HTTP delivery schedule",
            Self::BodyLengthMismatch => "response bytes do not match the scheduled body length",
        })
    }
}

impl std::error::Error for HttpScheduleError {}
