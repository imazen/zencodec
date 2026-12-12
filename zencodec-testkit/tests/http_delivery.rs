use std::io::{self, Read};
use std::num::NonZeroU64;
use std::time::Duration;

use zencodec::decode::{Decode, DecodeJob, DecoderConfig};
use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
use zencodec_io::{CollectSink, pump_read_to_sink};
use zencodec_testkit::TestImage;
use zencodec_testkit::http::{Connection, HttpProfile, HttpScheduleError, HttpVersion};
use zencodec_testkit::reference::{ReferenceDecoderConfig, ReferenceEncoderConfig};

const RTT: Duration = Duration::from_millis(40);
const RATE: NonZeroU64 = NonZeroU64::new(1_500_000).unwrap();

fn profile(version: HttpVersion) -> HttpProfile {
    HttpProfile::new(version, RTT, RATE)
}

#[test]
fn packet_sizes_charge_full_and_short_packets() {
    let tcp = profile(HttpVersion::Http1).schedule(&[1437]).unwrap();
    let packets = tcp.deliveries();
    assert_eq!(packets.len(), 2);
    assert_eq!(packets[0].range(), 0..1436);
    assert_eq!(packets[0].at(), RTT + Duration::from_millis(1));
    assert_eq!(packets[1].range(), 1436..1437);
    assert_eq!(
        packets[1].at(),
        packets[0].at() + Duration::from_nanos(43_334)
    );

    let quic = profile(HttpVersion::Http3)
        .with_packet_size(1350, 80)
        .unwrap()
        .schedule(&[1271])
        .unwrap();
    let packets = quic.deliveries();
    assert_eq!(packets.len(), 2);
    assert_eq!(packets[0].range(), 0..1270);
    assert_eq!(packets[0].at(), RTT + Duration::from_micros(900));
    assert_eq!(packets[1].range(), 1270..1271);
    assert_eq!(packets[1].at(), packets[0].at() + Duration::from_micros(54));
}

#[test]
fn cold_connections_pay_setup_and_initial_flights() {
    for (version, setup_rtts) in [
        (HttpVersion::Http1, 3),
        (HttpVersion::Http2, 3),
        (HttpVersion::Http3, 2),
    ] {
        let reused = profile(version).schedule(&[60_000]).unwrap();
        let cold = profile(version)
            .with_connection(Connection::Cold)
            .schedule(&[60_000])
            .unwrap();
        let resumed = profile(version)
            .with_connection(Connection::Resumed)
            .schedule(&[60_000])
            .unwrap();
        let warm = reused.deliveries();
        let cold = cold.deliveries();
        let resumed = resumed.deliveries();
        assert_eq!(cold[0].at() - warm[0].at(), RTT * (setup_rtts - 1));
        assert_eq!(cold[0].at() - resumed[0].at(), RTT);
        assert_eq!(cold[9].at() - cold[0].at(), warm[9].at() - warm[0].at());
        assert_eq!(cold[10].at() - cold[0].at(), RTT);
        assert_eq!(cold[30].at() - cold[0].at(), RTT * 2);
        assert_eq!(resumed[10].at() - resumed[0].at(), RTT);
    }
}

#[test]
fn tcp_holds_later_responses_through_a_gap_while_quic_delivers_them() {
    let delay = Duration::from_millis(100);
    let lengths = [32_768, 2_400];
    let schedule = |version| {
        profile(version)
            .schedule_with_delay(&lengths, |response, offset| {
                if (response, offset) == (0, 0) {
                    delay
                } else {
                    Duration::ZERO
                }
            })
            .unwrap()
    };

    let h1 = schedule(HttpVersion::Http1);
    let h2 = schedule(HttpVersion::Http2);
    let h3 = schedule(HttpVersion::Http3);
    let first_offset = |deliveries: &[zencodec_testkit::http::BodyDelivery]| {
        let first = deliveries.iter().position(|d| d.response() == 1).unwrap();
        deliveries[first - 1].range().end
    };
    assert_eq!(first_offset(h1.deliveries()), lengths[0]);
    assert_eq!(first_offset(h2.deliveries()), 16_384);
    for tcp in [h1, h2] {
        assert!(
            tcp.deliveries()
                .iter()
                .all(|event| event.at() == RTT + Duration::from_millis(101))
        );
    }

    let deliveries = h3.deliveries();
    assert_eq!(deliveries[0].response(), 1);
    assert_eq!(deliveries[0].range(), 0..1_200);
    assert_eq!(deliveries[1].response(), 1);
    assert_eq!(deliveries[1].range(), 1_200..2_400);
    let first_quic_packet = RTT + Duration::from_nanos(853_334);
    assert_eq!(
        deliveries[0].at(),
        first_quic_packet + Duration::from_nanos(853_334)
    );
    assert!(
        deliveries[2..]
            .iter()
            .all(|event| event.response() == 0 && event.at() == first_quic_packet + delay)
    );
}

#[test]
fn reader_resumes_short_reads_and_releases_reordered_bytes_together() {
    let bytes: Vec<_> = (0..5000).map(|i| (i % 251) as u8).collect();
    let schedule = profile(HttpVersion::Http3)
        .schedule_with_delay(&[bytes.len(), 0], |_, offset| {
            if offset == 0 {
                Duration::from_millis(10)
            } else {
                Duration::ZERO
            }
        })
        .unwrap();

    let mut calls = Vec::new();
    let mut reader = schedule
        .reader(0, &bytes, |time| {
            calls.push(time);
            if calls.len() == 1 {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "scripted wait failure",
                ))
            } else {
                Ok(())
            }
        })
        .unwrap();
    let mut short = [0; 7];
    assert_eq!(reader.read(&mut []).unwrap(), 0);
    assert_eq!(
        reader.read(&mut short).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
    assert_eq!(reader.read(&mut short).unwrap(), short.len());
    assert_eq!(short, bytes[..short.len()]);
    let mut rest = [0; 5000];
    assert_eq!(reader.read(&mut rest).unwrap(), bytes.len() - short.len());
    assert_eq!(rest[..bytes.len() - short.len()], bytes[short.len()..]);
    assert_eq!(reader.read(&mut short).unwrap(), 0);
    drop(reader);
    let release = RTT + Duration::from_nanos(10_853_334);
    assert_eq!(calls, [release, release]);

    let mut empty = schedule
        .reader(1, &[], |_| panic!("empty body waited"))
        .unwrap();
    assert_eq!(empty.read(&mut short).unwrap(), 0);
}

#[test]
fn invalid_inputs_return_typed_errors() {
    let profile = profile(HttpVersion::Http3);
    let packet_error = profile.with_packet_size(80, 80).unwrap_err();
    assert_eq!(*packet_error.error(), HttpScheduleError::InvalidPacketSize);
    assert_eq!(
        packet_error.error().to_string(),
        "packet overhead leaves no body payload"
    );

    let too_late = profile.schedule_with_delay(&[1], |_, _| Duration::MAX);
    assert_eq!(
        *too_late.unwrap_err().error(),
        HttpScheduleError::TimeOverflow
    );
    let cold = HttpProfile::new(HttpVersion::Http1, Duration::MAX, RATE)
        .with_connection(Connection::Cold)
        .schedule(&[1]);
    assert_eq!(*cold.unwrap_err().error(), HttpScheduleError::TimeOverflow);
    let send_overflow = HttpProfile::new(HttpVersion::Http3, Duration::MAX, RATE).schedule(&[1]);
    assert_eq!(
        *send_overflow.unwrap_err().error(),
        HttpScheduleError::TimeOverflow
    );
    let flight_overflow =
        HttpProfile::new(HttpVersion::Http3, Duration::from_secs(u64::MAX / 2), RATE)
            .with_connection(Connection::Cold)
            .schedule(&[12_001]);
    assert_eq!(
        *flight_overflow.unwrap_err().error(),
        HttpScheduleError::TimeOverflow
    );
    let huge = profile.with_packet_size(81, 80).unwrap();
    for lengths in [&[usize::MAX][..], &[usize::MAX, 1][..]] {
        assert_eq!(
            *huge.schedule(lengths).unwrap_err().error(),
            HttpScheduleError::Allocation
        );
    }

    let schedule = profile.schedule(&[2]).unwrap();
    assert!(matches!(
        schedule
            .reader(1, &[], |_| Ok(()))
            .err()
            .map(|err| *err.error()),
        Some(HttpScheduleError::UnknownResponse)
    ));
    assert!(matches!(
        schedule
            .reader(0, &[1], |_| Ok(()))
            .err()
            .map(|err| *err.error()),
        Some(HttpScheduleError::BodyLengthMismatch)
    ));
}

#[test]
fn reference_codec_matches_one_shot_through_each_http_profile() {
    let image = TestImage::rgba8_gradient(127, 91);
    let encoded = ReferenceEncoderConfig::new()
        .job()
        .encoder()
        .unwrap()
        .encode(image.as_slice())
        .unwrap()
        .into_vec();
    let reference = ReferenceDecoderConfig
        .job()
        .decoder(encoded.as_slice().into(), &[])
        .unwrap()
        .decode()
        .unwrap();
    let expected = reference.pixels();

    for version in [HttpVersion::Http1, HttpVersion::Http2, HttpVersion::Http3] {
        let schedule = profile(version)
            .with_connection(Connection::Cold)
            .schedule_with_delay(&[4_000, encoded.len()], |response, offset| {
                if response == 0 && offset == 0 {
                    Duration::from_millis(60)
                } else {
                    Duration::ZERO
                }
            })
            .unwrap();
        let mut now = Duration::ZERO;
        let reader = schedule
            .reader(1, &encoded, |at| {
                assert!(at >= now);
                now = at;
                Ok(())
            })
            .unwrap();
        let mut decoder = ReferenceDecoderConfig
            .job()
            .dyn_incremental_decoder(&[])
            .unwrap();
        let mut sink = CollectSink::new();
        let result =
            pump_read_to_sink(reader, &mut *decoder, &mut sink, None, 8 * 1024, 64 * 1024).unwrap();
        assert_eq!((result.width, result.height), (127, 91));
        let actual = sink.as_pixel_view().unwrap();
        assert_eq!(actual.format(), expected.format());
        for y in 0..result.height {
            assert_eq!(actual.row(y), expected.row(y));
        }
        assert_eq!(
            now,
            schedule
                .deliveries()
                .iter()
                .rfind(|event| event.response() == 1)
                .unwrap()
                .at()
        );
    }
}
