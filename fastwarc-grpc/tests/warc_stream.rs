// Copyright 2026 Kristian Rickert
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Integration tests for `WarcService.ParseWarc`: archives from
//! `test-data` are streamed through an in-process server and
//! compared against direct `ArchiveIterator` runs with matching options.

mod common;

use rstest::rstest;
use std::io::Read;
use tokio_stream::StreamExt;

use common::{RecordOutcome, collect_warc, data_path, direct_options, group_responses, records_only};
use fastwarc::warc::iter::{ArchiveIterator, filter};
use fastwarc_grpc::convert;
use fastwarc_grpc::proto::fastwarc::v1 as pb;

/// Most tests leave HTTP parsing off unless it is part of the behavior under
/// test. An unset `parse_http` is covered separately as the local-API default.
fn default_config() -> pb::ParseWarcConfig {
    pb::ParseWarcConfig {
        parse_http: Some(false),
        ..Default::default()
    }
}

/// Iterate a fixture directly and return the record types in stream order.
fn direct_record_types(file: &str, config: &pb::ParseWarcConfig) -> Vec<pb::WarcRecordType> {
    let reader = std::fs::File::open(data_path(file)).unwrap();
    ArchiveIterator::with_options(reader, direct_options(config))
        .map(|r| convert::warc_record_type(r.unwrap().borrow().record_type()))
        .collect()
}

/// The reference plain-WARC stream: chunk contiguity, per-record pairing, and
/// record count/type parity with a direct iterator run.
#[tokio::test]
async fn stream_warcfile_plain() {
    let config = default_config();
    let responses = collect_warc("warcfile.warc", 8 << 10, &config).await;
    let outcomes = group_responses(&responses);
    assert!(outcomes.iter().all(|o| matches!(o, RecordOutcome::Record { .. })));
    assert_eq!(outcomes.len(), 50);

    let direct_types = direct_record_types("warcfile.warc", &config);
    assert_eq!(outcomes.len(), direct_types.len());
    for (outcome, expected_type) in outcomes.iter().zip(&direct_types) {
        let RecordOutcome::Record { metadata, .. } = outcome else {
            unreachable!();
        };
        assert_eq!(metadata.record_type, *expected_type as i32);
    }
}

/// An unset `parse_http` follows the `FastWARC` default and parses embedded
/// HTTP messages.
#[tokio::test]
async fn parse_http_defaults_true() {
    let responses = collect_warc("warcfile.warc", 8 << 10, &pb::ParseWarcConfig::default()).await;
    let outcomes = group_responses(&responses);
    let records = records_only(&outcomes);
    assert!(records.iter().any(|(metadata, _, _)| metadata.is_http));
    assert!(
        records
            .iter()
            .filter(|(metadata, _, _)| metadata.is_http)
            .all(|(metadata, _, _)| metadata.http_parsed)
    );
}

/// Gzip-, lz4-, and zstd-compressed input is detected transparently from magic
/// bytes (odd chunk size stresses reassembly across channel boundaries).
#[rstest]
#[case::gzip("warcfile.warc.gz")]
#[case::lz4("warcfile.warc.lz4")]
#[case::zstd("warcfile.warc.zst")]
#[tokio::test]
async fn stream_warcfile_compressed(#[case] file: &str) {
    let config = default_config();
    let responses = collect_warc(file, 997, &config).await;
    let outcomes = group_responses(&responses);
    assert!(
        outcomes.iter().all(|o| matches!(o, RecordOutcome::Record { .. })),
        "unexpected record_error for {file}"
    );

    let direct_types = direct_record_types(file, &config);
    assert_eq!(outcomes.len(), direct_types.len(), "record count mismatch for {file}");
    for (outcome, expected_type) in outcomes.iter().zip(&direct_types) {
        let RecordOutcome::Record { metadata, .. } = outcome else {
            unreachable!();
        };
        assert_eq!(metadata.record_type, *expected_type as i32);
    }
}

/// clipped.warc.gz contains a single record whose payload is truncated: the
/// gzip container is intact, so the WARC iterator ends cleanly and only the
/// payload is short. The service must not pass that off as a complete
/// record: it streams the bytes it has, then reports a non-recoverable
/// `record_error` and closes the aborted record with `record_end`.
#[rstest]
#[case::whole_block(false, pb::AutoDecode::Unspecified)]
#[case::http_body_transfer_decoded(true, pb::AutoDecode::Unspecified)]
#[case::http_body_raw(true, pb::AutoDecode::None)]
#[case::http_body_fully_decoded(true, pb::AutoDecode::All)]
#[tokio::test]
async fn stream_clipped_gz_reports_truncation(#[case] parse_http: bool, #[case] decode: pb::AutoDecode) {
    let config = pb::ParseWarcConfig {
        parse_http: Some(parse_http),
        decode_http_payload: decode as i32,
        ..Default::default()
    };
    let responses = collect_warc("clipped.warc.gz", 4096, &config).await;

    // Direct reference run: the payload bytes that exist.
    let reader = std::fs::File::open(data_path("clipped.warc.gz")).unwrap();
    let mut direct = Vec::new();
    for item in ArchiveIterator::with_options(reader, direct_options(&config)) {
        let record = item.unwrap();
        let mut record = record.borrow_mut();
        let mut payload = Vec::new();
        record.reader_mut().unwrap().read_to_end(&mut payload).unwrap();
        direct.push((record.content_length(), payload));
    }
    assert_eq!(direct.len(), 1);
    let (declared, direct_payload) = &direct[0];
    assert!((direct_payload.len() as u64) < *declared, "fixture should be clipped");

    // Wire sequence: start, chunks, error, end.
    let mut events = Vec::new();
    common::for_each_event(&responses, |r| events.push(r.kind.clone().unwrap()));
    let Some(pb::parse_warc_response::Kind::RecordStart(start)) = events.first() else {
        panic!("expected record_start first, got {:?}", events.first());
    };
    assert_eq!(start.metadata.as_ref().unwrap().content_length, *declared);
    let streamed: Vec<u8> = events
        .iter()
        .filter_map(|e| match e {
            pb::parse_warc_response::Kind::PayloadChunk(c) => Some(c.data.to_vec()),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(&streamed, direct_payload, "available payload bytes must still be streamed");

    let tail = &events[events.len() - 2..];
    let pb::parse_warc_response::Kind::RecordError(error) = &tail[0] else {
        panic!("expected record_error before the final record_end, got {:?}", tail[0]);
    };
    assert!(!error.recoverable);
    let missing = declared - direct_payload.len() as u64;
    assert_eq!(
        error.message,
        format!("failed to read record payload: input ended {missing} bytes before the end of the record")
    );
    let pb::parse_warc_response::Kind::RecordEnd(end) = &tail[1] else {
        panic!("expected record_end last, got {:?}", tail[1]);
    };
    assert_eq!(end.payload_length, direct_payload.len() as u64);

    // The protocol checker sees an aborted record, not a complete one.
    let outcomes = group_responses(&responses);
    assert!(records_only(&outcomes).is_empty());
}

/// An uncompressed upload that stops in the middle of a record body is the
/// same situation as a clipped file.
#[tokio::test]
async fn stream_cut_off_upload_reports_truncation() {
    let data = std::fs::read(data_path("warcfile.warc")).unwrap();
    let addr = common::start_warc_server().await;
    let mut client = common::connect_warc_client(addr).await;
    let config = pb::ParseWarcConfig {
        record_types: vec![pb::WarcRecordType::Response as i32],
        ..default_config()
    };
    // The second response record starts at byte 39775 and is ~100 KiB long.
    let requests = common::warc_requests(&data[..60_000], 16 << 10, &config);
    let mut stream = client
        .parse_warc(tokio_stream::iter(requests))
        .await
        .unwrap()
        .into_inner();
    let mut responses = Vec::new();
    while let Some(resp) = stream.message().await.unwrap() {
        responses.push(resp);
    }
    let outcomes = group_responses(&responses);
    assert_eq!(records_only(&outcomes).len(), 1, "the first response record is complete");
    let errors: Vec<_> = outcomes
        .iter()
        .filter_map(|o| match o {
            RecordOutcome::Error(e) => Some(e),
            RecordOutcome::Record { .. } => None,
        })
        .collect();
    assert_eq!(errors.len(), 1);
    assert!(!errors[0].recoverable);
    assert!(errors[0].message.contains("bytes before the end of the record"), "{}", errors[0].message);
}

/// ParseArchive shares the pipeline, so a clipped archive yields the
/// truncation as a non-recoverable error and no record.
#[tokio::test]
async fn parse_archive_clipped_reports_truncation() {
    let mut client = common::warc_client().await;
    let response = client
        .parse_archive(pb::ParseArchiveRequest {
            config: Some(default_config()),
            archive: std::fs::read(data_path("clipped.warc.gz")).unwrap().into(),
        })
        .await
        .unwrap()
        .into_inner();
    assert!(response.records.is_empty());
    assert_eq!(response.errors.len(), 1);
    assert!(!response.errors[0].recoverable);
    assert!(
        response.errors[0]
            .message
            .contains("bytes before the end of the record")
    );
}

/// The clueweb-quirk fixture needs quirks mode to parse at all.
#[tokio::test]
async fn stream_clueweb_quirk() {
    let config = pb::ParseWarcConfig {
        quirks_mode: true,
        ..Default::default()
    };
    let responses = collect_warc("clueweb-quirk.warc.gz", 8 << 10, &config).await;
    let outcomes = group_responses(&responses);
    assert!(outcomes.iter().all(|o| matches!(o, RecordOutcome::Record { .. })));

    let direct_types = direct_record_types("clueweb-quirk.warc.gz", &config);
    assert_eq!(outcomes.len(), direct_types.len());
    assert_eq!(outcomes.len(), 30);
}

/// Digest verification has the same skip behavior as a direct iterator.
#[tokio::test]
async fn verify_digests() {
    let config = pb::ParseWarcConfig {
        parse_http: Some(true),
        verify_digests: true,
        ..Default::default()
    };
    let responses = collect_warc("warcfile.warc", 8 << 10, &config).await;
    let outcomes = group_responses(&responses);
    let records = records_only(&outcomes);
    let direct_types = direct_record_types("warcfile.warc", &config);
    assert_eq!(records.len(), direct_types.len());
    assert!(
        records
            .iter()
            .zip(direct_types)
            .all(|((metadata, _, _), record_type)| { metadata.record_type == record_type as i32 })
    );

    let unverified = collect_warc("warcfile.warc", 8 << 10, &default_config()).await;
    assert!(records.len() < records_only(&group_responses(&unverified)).len());
}

#[rstest]
#[case::default(pb::AutoDecode::Unspecified, b"abc")]
#[case::stored(pb::AutoDecode::None, b"3\r\nabc\r\n0\r\n\r\n")]
#[tokio::test]
async fn http_transfer_decoding(#[case] mode: pb::AutoDecode, #[case] expected: &[u8]) {
    let http = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n";
    let archive = format!(
        "WARC/1.0\r\nWARC-Type: response\r\nWARC-Record-ID: <urn:uuid:transfer>\r\n\
         Content-Type: application/http; msgtype=response\r\nContent-Length: {}\r\n\r\n{http}\r\n\r\n",
        http.len()
    );
    let config = pb::ParseWarcConfig {
        decode_http_payload: mode as i32,
        ..Default::default()
    };
    let requests = common::warc_requests(archive.as_bytes(), 256, &config);
    let responses = common::warc_client()
        .await
        .parse_warc(tokio_stream::iter(requests))
        .await
        .unwrap()
        .into_inner()
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let outcomes = group_responses(&responses);
    assert!(matches!(outcomes.as_slice(), [RecordOutcome::Record { payload, .. }] if payload == expected));
}

/// One directly-parsed record for the losslessness comparison.
struct DirectRecord {
    payload: Vec<u8>,
    warc_raw_block: Vec<u8>,
    warc_fields: Vec<(Vec<u8>, Vec<u8>)>,
    http_raw_block: Option<Vec<u8>>,
    http_fields: Vec<(Vec<u8>, Vec<u8>)>,
}

/// Losslessness: reassembled payloads, verbatim header blocks, and ordered
/// header field pairs (including duplicates) must match the direct parse.
#[tokio::test]
async fn lossless_payload_and_headers() {
    let config = pb::ParseWarcConfig {
        parse_http: Some(true),
        decode_http_payload: pb::AutoDecode::All as i32,
        ..Default::default()
    };
    let responses = collect_warc("warcfile.warc", 8 << 10, &config).await;
    let outcomes = group_responses(&responses);
    let records = records_only(&outcomes);

    let reader = std::fs::File::open(data_path("warcfile.warc")).unwrap();
    let mut direct_records = Vec::new();
    for item in ArchiveIterator::with_options(reader, direct_options(&config)) {
        let record = item.unwrap();
        let mut record = record.borrow_mut();

        let mut warc_raw_block = Vec::new();
        record.headers().write(&mut warc_raw_block).unwrap();
        let warc_fields = record
            .headers()
            .items_bytes()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        let (http_raw_block, http_fields) = if let Some(http) = record.http_headers() {
            let mut raw = Vec::new();
            http.write(&mut raw).unwrap();
            (
                Some(raw),
                http.items_bytes()
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect(),
            )
        } else {
            (None, Vec::new())
        };
        let mut payload = Vec::new();
        record.reader_mut().unwrap().read_to_end(&mut payload).unwrap();
        direct_records.push(DirectRecord {
            payload,
            warc_raw_block,
            warc_fields,
            http_raw_block,
            http_fields,
        });
    }
    assert_eq!(records.len(), direct_records.len());

    let mut duplicate_header_records = 0;
    for ((metadata, payload, _), direct) in records.iter().zip(&direct_records) {
        assert_eq!(payload, &direct.payload, "payload mismatch at stream offset {}", metadata.stream_pos);

        let warc_headers = metadata.warc_headers.as_ref().unwrap();
        assert_eq!(warc_headers.raw_block, direct.warc_raw_block);
        let fields: Vec<(Vec<u8>, Vec<u8>)> = warc_headers
            .fields
            .iter()
            .map(|f| (f.name.clone(), f.value.clone()))
            .collect();
        assert_eq!(fields, direct.warc_fields, "WARC header fields mismatch at stream offset {}", metadata.stream_pos);

        match (&metadata.http_headers, &direct.http_raw_block) {
            (Some(streamed_http), Some(expected_raw)) => {
                assert_eq!(&streamed_http.raw_block, expected_raw);
                let http_fields: Vec<(Vec<u8>, Vec<u8>)> = streamed_http
                    .fields
                    .iter()
                    .map(|f| (f.name.clone(), f.value.clone()))
                    .collect();
                assert_eq!(http_fields, direct.http_fields, "HTTP header fields mismatch");

                // Duplicate header names (in order) must survive the round
                // trip; the full field-list equality above already proves
                // preservation, here we only verify the fixture exercises it.
                let mut names: Vec<&[u8]> = streamed_http.fields.iter().map(|f| f.name.as_slice()).collect();
                let total = names.len();
                names.sort_unstable();
                names.dedup();
                if names.len() != total {
                    duplicate_header_records += 1;
                }
            }
            (None, None) => {}
            _ => panic!("http_headers presence mismatch at stream offset {}", metadata.stream_pos),
        }
    }
    assert!(duplicate_header_records > 0, "fixture expected to contain duplicate HTTP headers");
}

/// The first request message must set `config`; anything else is rejected
/// with `InvalidArgument` before the stream starts.
#[tokio::test]
async fn first_message_must_be_config() {
    let mut client = common::warc_client().await;
    let requests = vec![pb::ParseWarcRequest {
        kind: Some(pb::parse_warc_request::Kind::Chunk(b"WARC/1.0\r\n".to_vec().into())),
    }];
    let status = client.parse_warc(tokio_stream::iter(requests)).await.unwrap_err();
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
}

/// A second `config` message mid-stream is a protocol violation and fails the
/// stream with `InvalidArgument`.
#[tokio::test]
async fn second_config_rejected() {
    let mut client = common::warc_client().await;
    let data = std::fs::read(data_path("warcfile.warc")).unwrap();
    let mut requests = vec![
        pb::ParseWarcRequest {
            kind: Some(pb::parse_warc_request::Kind::Config(default_config())),
        },
        pb::ParseWarcRequest {
            kind: Some(pb::parse_warc_request::Kind::Chunk(data[..8 << 10].to_vec().into())),
        },
        pb::ParseWarcRequest {
            kind: Some(pb::parse_warc_request::Kind::Config(default_config())),
        },
    ];
    requests.extend(data[8 << 10..].chunks(8 << 10).map(|chunk| pb::ParseWarcRequest {
        kind: Some(pb::parse_warc_request::Kind::Chunk(chunk.to_vec().into())),
    }));

    let mut stream = client
        .parse_warc(tokio_stream::iter(requests))
        .await
        .unwrap()
        .into_inner();
    let status = loop {
        match stream.message().await {
            Ok(Some(_)) => {}
            Ok(None) => panic!("stream ended without the expected InvalidArgument status"),
            Err(e) => break e,
        }
    };
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
}

/// An empty request `kind` after config is a protocol violation.
#[tokio::test]
async fn empty_kind_rejected() {
    let mut client = common::warc_client().await;
    let requests = vec![
        pb::ParseWarcRequest {
            kind: Some(pb::parse_warc_request::Kind::Config(default_config())),
        },
        pb::ParseWarcRequest { kind: None },
    ];

    let mut stream = client
        .parse_warc(tokio_stream::iter(requests))
        .await
        .unwrap()
        .into_inner();
    let status = loop {
        match stream.message().await {
            Ok(Some(_)) => {}
            Ok(None) => panic!("stream ended without the expected InvalidArgument status"),
            Err(e) => break e,
        }
    };
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
}

/// Empty archive: config only, no chunks: clean EOF, zero records.
#[tokio::test]
async fn empty_archive() {
    let mut client = common::warc_client().await;
    let requests = vec![pb::ParseWarcRequest {
        kind: Some(pb::parse_warc_request::Kind::Config(default_config())),
    }];
    let mut stream = client
        .parse_warc(tokio_stream::iter(requests))
        .await
        .unwrap()
        .into_inner();
    assert!(stream.message().await.unwrap().is_none());
}

/// Mid-stream WARC framing failure must emit one non-recoverable `record_error`
/// and end, never hang in a `No reader set` loop.
#[tokio::test]
async fn corrupt_midstream_ends_without_hang() {
    let data = common::corrupt_archive();
    let mut client = common::warc_client().await;
    let requests = common::warc_requests(&data, 64, &default_config());
    let mut stream = client
        .parse_warc(tokio_stream::iter(requests))
        .await
        .unwrap()
        .into_inner();

    let mut responses = Vec::new();
    while let Some(resp) = stream.message().await.unwrap() {
        responses.push(resp);
        assert!(responses.len() < 20, "parser appears to be looping on framing errors");
    }
    let outcomes = group_responses(&responses);
    assert!(matches!(
        outcomes.as_slice(),
        [RecordOutcome::Record { .. }, RecordOutcome::Error(error)] if !error.recoverable
    ));
}

/// Parser failure closes the response even when the client keeps uploading.
#[tokio::test]
async fn parser_finish_with_open_request_stream_completes() {
    let data = common::corrupt_archive();
    let mut client = common::warc_client().await;

    // Queue the config and all chunks up front, but keep `req_tx` alive so
    // the request stream stays open after the parser has given up.
    let (req_tx, req_rx) = tokio::sync::mpsc::channel::<pb::ParseWarcRequest>(16);
    for request in common::warc_requests(&data, 64, &default_config()) {
        req_tx.send(request).await.unwrap();
    }

    let mut stream = client
        .parse_warc(tokio_stream::wrappers::ReceiverStream::new(req_rx))
        .await
        .unwrap()
        .into_inner();

    let collect = async {
        let mut responses = Vec::new();
        while let Some(resp) = stream.message().await.unwrap() {
            responses.push(resp);
        }
        responses
    };
    let responses = tokio::time::timeout(std::time::Duration::from_secs(10), collect)
        .await
        .expect("response stream did not complete while the request stream stayed open");

    let outcomes = group_responses(&responses);
    assert!(matches!(
        outcomes.as_slice(),
        [RecordOutcome::Record { .. }, RecordOutcome::Error(error)] if !error.recoverable
    ));
    drop(req_tx);
}

/// Oversized HTTP headers fail recoverably; the following record still parses.
///
/// `max_header_len` applies to both WARC and HTTP headers, so the fixture keeps
/// WARC headers under the cap while the embedded HTTP block exceeds it.
#[tokio::test]
async fn http_parse_failure_is_recoverable() {
    use std::io::Write;

    let http_hdr = format!("HTTP/1.1 200 OK\r\nX: {}\r\n\r\nbody", "A".repeat(400));
    let payload = http_hdr.as_bytes();
    let mut data = Vec::new();
    write!(
        data,
        "WARC/1.0\r\nWARC-Type: response\r\nWARC-Record-ID: <urn:uuid:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa>\r\nWARC-Date: 2020-01-01T00:00:00Z\r\nContent-Type: application/http; msgtype=response\r\nContent-Length: {}\r\n\r\n",
        payload.len()
    )
    .unwrap();
    data.extend_from_slice(payload);
    data.extend_from_slice(b"\r\n\r\n");
    write!(
        data,
        "WARC/1.0\r\nWARC-Type: resource\r\nWARC-Record-ID: <urn:uuid:bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb>\r\nWARC-Date: 2020-01-01T00:00:00Z\r\nContent-Length: 1\r\n\r\nZ\r\n\r\n"
    )
    .unwrap();

    let config = pb::ParseWarcConfig {
        parse_http: Some(true),
        max_header_len: 256,
        ..Default::default()
    };
    let mut client = common::warc_client().await;
    let requests = common::warc_requests(&data, 256, &config);
    let mut stream = client
        .parse_warc(tokio_stream::iter(requests))
        .await
        .unwrap()
        .into_inner();
    let mut responses = Vec::new();
    while let Some(resp) = stream.message().await.unwrap() {
        responses.push(resp);
    }
    let outcomes = group_responses(&responses);
    assert!(
        matches!(
            outcomes.as_slice(),
            [
                RecordOutcome::Error(error),
                RecordOutcome::Record { metadata, .. }
            ] if error.recoverable
                && error.message.contains("HTTP")
                && metadata.record_type == pb::WarcRecordType::Resource as i32
        ),
        "unexpected outcomes: {outcomes:?}"
    );
}

/// Records excluded by `record_types` are skipped before HTTP parsing, so a
/// malformed HTTP block in a filtered-out record does not surface an error.
#[tokio::test]
async fn filtered_record_type_skips_http_parse_failure() {
    use std::io::Write;

    let http_hdr = format!("HTTP/1.1 200 OK\r\nX: {}\r\n\r\nbody", "A".repeat(400));
    let payload = http_hdr.as_bytes();
    let mut data = Vec::new();
    write!(
        data,
        "WARC/1.0\r\nWARC-Type: response\r\nWARC-Record-ID: <urn:uuid:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa>\r\nWARC-Date: 2020-01-01T00:00:00Z\r\nContent-Type: application/http; msgtype=response\r\nContent-Length: {}\r\n\r\n",
        payload.len()
    )
    .unwrap();
    data.extend_from_slice(payload);
    data.extend_from_slice(b"\r\n\r\n");
    write!(
        data,
        "WARC/1.0\r\nWARC-Type: resource\r\nWARC-Record-ID: <urn:uuid:bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb>\r\nWARC-Date: 2020-01-01T00:00:00Z\r\nContent-Length: 1\r\n\r\nZ\r\n\r\n"
    )
    .unwrap();

    let config = pb::ParseWarcConfig {
        parse_http: Some(true),
        max_header_len: 256,
        record_types: vec![pb::WarcRecordType::Resource as i32],
        ..Default::default()
    };
    let mut client = common::warc_client().await;
    let requests = common::warc_requests(&data, 256, &config);
    let mut stream = client
        .parse_warc(tokio_stream::iter(requests))
        .await
        .unwrap()
        .into_inner();
    let mut responses = Vec::new();
    while let Some(resp) = stream.message().await.unwrap() {
        responses.push(resp);
    }
    let outcomes = group_responses(&responses);
    assert!(
        matches!(
            outcomes.as_slice(),
            [RecordOutcome::Record { metadata, .. }] if metadata.record_type == pb::WarcRecordType::Resource as i32
        ),
        "unexpected outcomes: {outcomes:?}"
    );
}

#[tokio::test]
async fn unsupported_http_encoding_is_recoverable() {
    use std::io::Write;

    let http = "HTTP/1.1 200 OK\r\nContent-Encoding: x-unsupported\r\nContent-Length: 4\r\n\r\nbody";
    let mut data = Vec::new();
    write!(
        data,
        "WARC/1.0\r\nWARC-Type: response\r\nWARC-Record-ID: <urn:uuid:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa>\r\nWARC-Date: 2020-01-01T00:00:00Z\r\nContent-Type: application/http; msgtype=response\r\nContent-Length: {}\r\n\r\n{http}\r\n\r\n",
        http.len()
    )
    .unwrap();
    // The following record is still readable after decoder setup fails.
    write!(
        data,
        "WARC/1.0\r\nWARC-Type: resource\r\nWARC-Record-ID: <urn:uuid:bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb>\r\nWARC-Date: 2020-01-01T00:00:00Z\r\nContent-Length: 1\r\n\r\nZ\r\n\r\n"
    )
    .unwrap();

    let config = pb::ParseWarcConfig {
        parse_http: Some(true),
        decode_http_payload: pb::AutoDecode::All as i32,
        ..Default::default()
    };
    let mut client = common::warc_client().await;
    let requests = common::warc_requests(&data, 256, &config);
    let mut stream = client
        .parse_warc(tokio_stream::iter(requests))
        .await
        .unwrap()
        .into_inner();
    let mut responses = Vec::new();
    while let Some(resp) = stream.message().await.unwrap() {
        responses.push(resp);
        assert!(responses.len() < 20, "parser appears to be looping after a decoder setup failure");
    }
    let outcomes = group_responses(&responses);
    assert!(
        matches!(
            outcomes.as_slice(),
            [RecordOutcome::Error(error), RecordOutcome::Record { metadata, payload, .. }] if error.recoverable
                && error.message.contains("-Encoding: x-unsupported")
                && metadata.record_type == pb::WarcRecordType::Resource as i32
                && payload.as_slice() == b"Z"
        ),
        "unexpected outcomes: {outcomes:?}"
    );
}

/// Large WARC and HTTP headers remain below the gRPC message cap when the
/// configured parser limit permits them.
#[tokio::test]
async fn megabyte_header_blocks_stream_losslessly() {
    use std::io::Write;

    let large_value = "A".repeat(1 << 20);
    let http = format!("HTTP/1.1 200 OK\r\nX-Large: {large_value}\r\n\r\nbody");
    let mut data = Vec::new();
    write!(
        data,
        "WARC/1.0\r\nWARC-Type: response\r\nWARC-Record-ID: <urn:uuid:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa>\r\nWARC-Date: 2020-01-01T00:00:00Z\r\nContent-Type: application/http; msgtype=response\r\nX-Large: {large_value}\r\nContent-Length: {}\r\n\r\n{http}\r\n\r\n",
        http.len()
    )
    .unwrap();

    let config = pb::ParseWarcConfig {
        parse_http: Some(true),
        max_header_len: 2 << 20,
        ..Default::default()
    };
    let mut client = common::warc_client().await;
    let requests = common::warc_requests(&data, 64 << 10, &config);
    let mut stream = client
        .parse_warc(tokio_stream::iter(requests))
        .await
        .unwrap()
        .into_inner();
    let mut responses = Vec::new();
    while let Some(response) = stream.message().await.unwrap() {
        responses.push(response);
    }

    let outcomes = group_responses(&responses);
    let records = records_only(&outcomes);
    assert_eq!(records.len(), 1);
    let metadata = records[0].0;
    assert!(metadata.warc_headers.as_ref().unwrap().raw_block.len() > 1 << 20);
    assert!(metadata.http_headers.as_ref().unwrap().raw_block.len() > 1 << 20);
}

/// Header limits that could exceed one response message are rejected before
/// parsing starts.
#[tokio::test]
async fn excessive_header_limit_is_rejected() {
    let config = pb::ParseWarcConfig {
        max_header_len: (2 << 20) + 1,
        ..Default::default()
    };
    let mut client = common::warc_client().await;
    let error = client
        .parse_warc(tokio_stream::iter([pb::ParseWarcRequest {
            kind: Some(pb::parse_warc_request::Kind::Config(config)),
        }]))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
}

/// Client-controlled allocation and response sizes are rejected before the
/// parser task starts.
#[rstest]
#[case::payload_chunk(pb::ParseWarcConfig { payload_chunk_size: (8 << 20) + 1, ..Default::default() })]
#[case::input_buffer(pb::ParseWarcConfig { input_buffer_size: (16 << 20) + 1, ..Default::default() })]
#[case::inverted_lengths(pb::ParseWarcConfig { min_content_length: Some(2), max_content_length: Some(1), ..Default::default() })]
#[tokio::test]
async fn excessive_buffer_and_chunk_limits_are_rejected(#[case] config: pb::ParseWarcConfig) {
    let mut client = common::warc_client().await;
    let error = client
        .parse_warc(tokio_stream::iter([pb::ParseWarcRequest {
            kind: Some(pb::parse_warc_request::Kind::Config(config)),
        }]))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
}

/// `record_types` filter keeps only the requested types (Python parity).
#[tokio::test]
async fn filter_record_types_response_only() {
    let config = pb::ParseWarcConfig {
        record_types: vec![pb::WarcRecordType::Response as i32],
        ..Default::default()
    };
    let responses = collect_warc("warcfile.warc", 8 << 10, &config).await;
    let outcomes = group_responses(&responses);
    let records = records_only(&outcomes);
    assert!(!records.is_empty());
    assert!(
        records
            .iter()
            .all(|(m, _, _)| m.record_type == pb::WarcRecordType::Response as i32)
    );

    // Direct filtered count for parity.
    let reader = std::fs::File::open(data_path("warcfile.warc")).unwrap();
    let mask = convert::record_types_mask(&config.record_types);
    let mut direct = 0usize;
    for item in
        ArchiveIterator::with_options(reader, direct_options(&config)).with_filter(filter::has_record_type(mask))
    {
        item.unwrap();
        direct += 1;
    }
    assert_eq!(records.len(), direct);
}

/// Content-length bounds skip records outside the window.
#[tokio::test]
async fn filter_content_length_bounds() {
    let config = pb::ParseWarcConfig {
        parse_http: Some(false),
        min_content_length: Some(100),
        max_content_length: Some(10_000),
        ..Default::default()
    };
    let responses = collect_warc("warcfile.warc", 8 << 10, &config).await;
    let outcomes = group_responses(&responses);
    let records = records_only(&outcomes);
    assert!(!records.is_empty());
    for (m, _, _) in &records {
        assert!(m.content_length >= 100);
        assert!(m.content_length <= 10_000);
    }
}

/// Content-length filters see the parsed HTTP payload length, matching
/// `ArchiveIterator::with_filter`.
#[tokio::test]
async fn filter_content_length_runs_after_http_parse() {
    use std::io::Write;

    let http = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\nbody";
    let mut data = Vec::new();
    write!(
        data,
        "WARC/1.0\r\nWARC-Type: response\r\nWARC-Record-ID: <urn:uuid:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa>\r\nWARC-Date: 2020-01-01T00:00:00Z\r\nContent-Type: application/http; msgtype=response\r\nContent-Length: {}\r\n\r\n",
        http.len()
    )
    .unwrap();
    data.extend_from_slice(http);
    data.extend_from_slice(b"\r\n\r\n");

    let config = pb::ParseWarcConfig {
        parse_http: Some(true),
        max_content_length: Some(4),
        ..Default::default()
    };
    let direct_count = ArchiveIterator::with_options(
        std::io::Cursor::new(data.clone()),
        fastwarc::warc::iter::ArchiveIteratorOptions::default(),
    )
    .with_filter(filter::has_content_length_lte(4))
    .count();
    assert_eq!(direct_count, 1);

    let mut client = common::warc_client().await;
    let requests = common::warc_requests(&data, 64, &config);
    let mut stream = client
        .parse_warc(tokio_stream::iter(requests))
        .await
        .unwrap()
        .into_inner();
    let mut responses = Vec::new();
    while let Some(response) = stream.message().await.unwrap() {
        responses.push(response);
    }
    let outcomes = group_responses(&responses);
    let records = records_only(&outcomes);
    assert_eq!(records.len(), direct_count);
    assert_eq!(records[0].0.content_length, 4);
}

/// Builtin `IS_HTTP` filter matches the crate predicate.
#[tokio::test]
async fn filter_builtin_is_http() {
    let config = pb::ParseWarcConfig {
        filters: vec![pb::BuiltinFilter::IsHttp as i32],
        ..Default::default()
    };
    let responses = collect_warc("warcfile.warc", 8 << 10, &config).await;
    let outcomes = group_responses(&responses);
    let records = records_only(&outcomes);
    assert!(!records.is_empty());
    assert!(records.iter().all(|(m, _, _)| m.is_http));
}

/// block-sized-records fixture: record count parity with a direct iterator.
#[tokio::test]
async fn stream_block_sized_records() {
    let config = default_config();
    let responses = collect_warc("block-sized-records.warc", 4096, &config).await;
    let outcomes = group_responses(&responses);
    assert!(outcomes.iter().all(|o| matches!(o, RecordOutcome::Record { .. })));
    let direct_types = direct_record_types("block-sized-records.warc", &config);
    assert_eq!(outcomes.len(), direct_types.len());
    assert!(!outcomes.is_empty());
}

/// The unary `ParseArchive` must return exactly what a folded `ParseWarc`
/// stream yields for the same input and config: same records in order, same
/// metadata and same payload bytes. Exercised on plain and gzip input.
#[rstest]
#[case::plain("warcfile.warc")]
#[case::gzip("warcfile.warc.gz")]
#[tokio::test]
async fn unary_matches_stream(#[case] file: &str) {
    let config = pb::ParseWarcConfig {
        parse_http: Some(true),
        verify_digests: true,
        ..Default::default()
    };
    let responses = collect_warc(file, 8 << 10, &config).await;
    let outcomes = group_responses(&responses);
    let streamed = records_only(&outcomes);

    let mut client = common::warc_client().await;
    let unary = client
        .parse_archive(pb::ParseArchiveRequest {
            config: Some(config),
            archive: std::fs::read(data_path(file)).unwrap().into(),
        })
        .await
        .unwrap()
        .into_inner();

    assert!(unary.errors.is_empty(), "unexpected errors for {file}");
    assert_eq!(unary.records.len(), streamed.len(), "record count mismatch for {file}");
    for (record, (metadata, payload, end)) in unary.records.iter().zip(&streamed) {
        assert_eq!(record.metadata.as_ref().unwrap(), *metadata);
        assert_eq!(record.payload.as_slice(), *payload);
        assert_eq!(record.payload.len(), usize::try_from(end.payload_length).unwrap());
    }
}

/// A `ParseArchive` request without `config` is rejected with
/// `InvalidArgument`, mirroring the stream's first-message rule.
#[tokio::test]
async fn unary_requires_config() {
    let mut client = common::warc_client().await;
    let status = client
        .parse_archive(pb::ParseArchiveRequest {
            config: None,
            archive: Vec::new().into(),
        })
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
}

/// `archive_path` belongs to the streaming RPC and must not be silently
/// ignored by the unary request.
#[tokio::test]
async fn unary_rejects_archive_path() {
    let mut client = common::warc_client().await;
    let status = client
        .parse_archive(pb::ParseArchiveRequest {
            config: Some(pb::ParseWarcConfig {
                archive_path: data_path("warcfile.warc").to_string_lossy().into_owned(),
                ..Default::default()
            }),
            archive: Vec::new().into(),
        })
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
}

/// An empty archive parses to an empty response, not an error.
#[tokio::test]
async fn unary_empty_archive() {
    let mut client = common::warc_client().await;
    let response = client
        .parse_archive(pb::ParseArchiveRequest {
            config: Some(default_config()),
            archive: Vec::new().into(),
        })
        .await
        .unwrap()
        .into_inner();
    assert!(response.records.is_empty());
    assert!(response.errors.is_empty());
}

/// A small compressed request must not produce an oversized unary response.
#[tokio::test]
async fn unary_rejects_oversized_decoded_archive() {
    use std::io::Write;

    // One record whose payload alone exceeds the response budget. The zeros
    // compress to a few KiB, far below the 16 MiB request message limit.
    let payload_len = fastwarc_grpc::defaults::MAX_UNARY_RESPONSE_SIZE + (1 << 20);
    let mut archive = Vec::with_capacity(payload_len + 512);
    write!(
        archive,
        "WARC/1.0\r\nWARC-Type: resource\r\nWARC-Record-ID: <urn:uuid:33333333-3333-3333-3333-333333333333>\r\nWARC-Date: 2020-01-01T00:00:00Z\r\nContent-Length: {payload_len}\r\n\r\n"
    )
    .unwrap();
    archive.resize(archive.len() + payload_len, 0);
    archive.extend_from_slice(b"\r\n\r\n");

    let mut writer = fastwarc::stream_io::gzip::GzipWriter::new(Vec::new());
    writer.write_all(&archive).unwrap();
    let compressed = writer.into_inner().unwrap();
    assert!(
        compressed.len() < fastwarc_grpc::transport::MAX_MESSAGE_SIZE,
        "test premise broken: compressed archive must fit the request limit"
    );

    let mut client = common::warc_client().await;
    let status = client
        .parse_archive(pb::ParseArchiveRequest {
            config: Some(default_config()),
            archive: compressed.into(),
        })
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::ResourceExhausted);
}

/// A framing failure mid-archive returns the records parsed so far plus one
/// non-recoverable error; partial results are kept, not discarded.
#[tokio::test]
async fn unary_reports_framing_error() {
    let mut client = common::warc_client().await;
    let response = client
        .parse_archive(pb::ParseArchiveRequest {
            config: Some(default_config()),
            archive: common::corrupt_archive().into(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.records.len(), 1);
    assert_eq!(response.records[0].metadata.as_ref().unwrap().record_type, pb::WarcRecordType::Warcinfo as i32);
    assert_eq!(response.errors.len(), 1);
    assert!(!response.errors[0].recoverable);
}

/// Client cancel while payloads are flowing: dropping the response stream
/// closes the response channel, which stops the parser. The server must
/// survive the cancel and serve subsequent RPCs on the same connection.
#[tokio::test]
async fn client_cancel_mid_stream() {
    let data = std::fs::read(data_path("warcfile.warc")).unwrap();
    cancel_stream_and_reuse_connection(common::warc_requests(&data, 8 << 10, &default_config())).await;
}

#[tokio::test]
async fn archive_path_client_cancel_mid_stream() {
    let config = pb::ParseWarcConfig {
        archive_path: data_path("warcfile.warc").to_string_lossy().into_owned(),
        payload_chunk_size: 64,
        ..default_config()
    };
    cancel_stream_and_reuse_connection(vec![pb::ParseWarcRequest {
        kind: Some(pb::parse_warc_request::Kind::Config(config)),
    }])
    .await;
}

/// Cancel active responses, then verify that the same connection remains usable.
async fn cancel_stream_and_reuse_connection(requests: Vec<pb::ParseWarcRequest>) {
    let mut client = common::warc_client().await;

    // Cancel several in-flight parses after a few messages each.
    for _ in 0..3 {
        let mut stream = client
            .parse_warc(tokio_stream::iter(requests.clone()))
            .await
            .unwrap()
            .into_inner();
        for _ in 0..5 {
            assert!(stream.message().await.unwrap().is_some());
        }
        drop(stream);
    }

    // The same connection must still complete a full parse afterwards.
    let mut stream = client
        .parse_warc(tokio_stream::iter(requests))
        .await
        .unwrap()
        .into_inner();
    let mut responses = Vec::new();
    while let Some(resp) = stream.message().await.unwrap() {
        responses.push(resp);
    }
    let outcomes = group_responses(&responses);
    assert_eq!(outcomes.len(), 50);
    assert!(outcomes.iter().all(|o| matches!(o, RecordOutcome::Record { .. })));
}

/// `include_payload=false` / `include_headers=false` still emits one start/end
/// pair per record, with Content-Length on `record_end` and no payload copies.
#[tokio::test]
async fn omit_payload_and_headers_counts_records() {
    let config = pb::ParseWarcConfig {
        include_payload: Some(false),
        include_headers: Some(false),
        ..Default::default()
    };
    let responses = collect_warc("warcfile.warc", 8 << 10, &config).await;
    let mut starts = 0u64;
    let mut chunks = 0u64;
    let mut ends = 0u64;
    let mut last_len = 0u64;
    common::for_each_event(&responses, |resp| match resp.kind.as_ref().unwrap() {
        pb::parse_warc_response::Kind::RecordStart(start) => {
            let metadata = start.metadata.as_ref().unwrap();
            assert!(metadata.warc_headers.is_none());
            assert!(metadata.http_headers.is_none());
            last_len = metadata.content_length;
            starts += 1;
        }
        pb::parse_warc_response::Kind::PayloadChunk(_) => chunks += 1,
        pb::parse_warc_response::Kind::RecordEnd(end) => {
            assert_eq!(end.payload_length, last_len);
            ends += 1;
        }
        pb::parse_warc_response::Kind::RecordError(e) => panic!("unexpected record_error: {}", e.message),
        pb::parse_warc_response::Kind::Batch(_) => panic!("nested batch after flatten"),
    });
    assert_eq!(starts, 50);
    assert_eq!(ends, 50);
    assert_eq!(chunks, 0);
}

/// `include_headers=false` omits the raw header blocks but still populates
/// parsed scalar metadata: `record_id`, `record_date`, `http_content_type`,
/// and `http_charset`.
#[tokio::test]
async fn omit_headers_keeps_scalar_metadata() {
    use std::io::Write;

    let http = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nbody";
    let mut data = Vec::new();
    write!(
        data,
        "WARC/1.0\r\nWARC-Type: response\r\nWARC-Record-ID: <urn:uuid:bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb>\r\nWARC-Date: 2020-01-02T03:04:05Z\r\nContent-Type: application/http; msgtype=response\r\nContent-Length: {}\r\n\r\n",
        http.len()
    )
    .unwrap();
    data.extend_from_slice(http);
    data.extend_from_slice(b"\r\n\r\n");

    let config = pb::ParseWarcConfig {
        parse_http: Some(true),
        include_payload: Some(false),
        include_headers: Some(false),
        ..Default::default()
    };
    let mut client = common::warc_client().await;
    let requests = common::warc_requests(&data, 64, &config);
    let mut stream = client
        .parse_warc(tokio_stream::iter(requests))
        .await
        .unwrap()
        .into_inner();
    let mut responses = Vec::new();
    while let Some(resp) = stream.message().await.unwrap() {
        responses.push(resp);
    }
    let mut starts = 0u64;
    common::for_each_event(&responses, |resp| match resp.kind.as_ref().unwrap() {
        pb::parse_warc_response::Kind::RecordStart(start) => {
            let metadata = start.metadata.as_ref().unwrap();
            assert!(metadata.warc_headers.is_none());
            assert!(metadata.http_headers.is_none());
            assert_eq!(metadata.record_id.as_deref(), Some("<urn:uuid:bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb>"));
            let timestamp = metadata.record_date.as_ref().unwrap();
            assert_eq!(timestamp.seconds, 1_577_934_245); // 2020-01-02T03:04:05Z
            assert_eq!(metadata.http_content_type.as_deref(), Some("text/plain"));
            assert_eq!(metadata.http_charset.as_deref(), Some("utf-8"));
            starts += 1;
        }
        pb::parse_warc_response::Kind::RecordError(e) => panic!("unexpected record_error: {}", e.message),
        _ => {}
    });
    assert_eq!(starts, 1);
}

/// `archive_path` parses a file on the server without uploading chunks.
#[tokio::test]
async fn archive_path_counts_records_without_chunks() {
    let config = pb::ParseWarcConfig {
        include_payload: Some(false),
        include_headers: Some(false),
        archive_path: data_path("warcfile.warc").to_string_lossy().into_owned(),
        response_batch_size: 8,
        ..Default::default()
    };
    let mut client = common::warc_client().await;
    let requests = vec![pb::ParseWarcRequest {
        kind: Some(pb::parse_warc_request::Kind::Config(config)),
    }];
    let mut stream = client
        .parse_warc(tokio_stream::iter(requests))
        .await
        .unwrap()
        .into_inner();
    let mut responses = Vec::new();
    while let Some(resp) = stream.message().await.unwrap() {
        responses.push(resp);
    }
    let mut ends = 0u64;
    common::for_each_event(&responses, |resp| {
        if matches!(resp.kind.as_ref(), Some(pb::parse_warc_response::Kind::RecordEnd(_))) {
            ends += 1;
        }
    });
    assert_eq!(ends, 50);
}

#[tokio::test]
async fn archive_path_ignores_chunks_and_completes_with_open_request_stream() {
    let config = pb::ParseWarcConfig {
        archive_path: data_path("warcfile.warc").to_string_lossy().into_owned(),
        ..default_config()
    };
    let mut client = common::warc_client().await;
    let (tx, rx) = tokio::sync::mpsc::channel(2);
    tx.send(pb::ParseWarcRequest {
        kind: Some(pb::parse_warc_request::Kind::Config(config)),
    })
    .await
    .unwrap();
    tx.send(pb::ParseWarcRequest {
        kind: Some(pb::parse_warc_request::Kind::Chunk(b"not archive data".to_vec().into())),
    })
    .await
    .unwrap();
    let mut stream = client
        .parse_warc(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .unwrap()
        .into_inner();
    let responses = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut responses = Vec::new();
        while let Some(response) = stream.message().await.unwrap() {
            responses.push(response);
        }
        responses
    })
    .await
    .expect("local-file parser waited for the request stream to close");
    let outcomes = group_responses(&responses);
    assert_eq!(outcomes.len(), 50);
    assert!(
        outcomes
            .iter()
            .all(|outcome| matches!(outcome, RecordOutcome::Record { .. }))
    );
    drop(tx);
}

/// Batched responses flatten to the same records as the 1:1 wire.
#[tokio::test]
async fn batched_stream_matches_unbatched() {
    let unbatched = group_responses(&collect_warc("warcfile.warc", 8 << 10, &default_config()).await);
    let batched_config = pb::ParseWarcConfig {
        response_batch_size: 8,
        ..default_config()
    };
    let batched_raw = collect_warc("warcfile.warc", 8 << 10, &batched_config).await;
    assert!(
        batched_raw
            .iter()
            .any(|r| matches!(r.kind, Some(pb::parse_warc_response::Kind::Batch(_)))),
        "expected at least one batch message"
    );
    let batched = group_responses(&batched_raw);
    assert_eq!(unbatched.len(), batched.len());
    assert_eq!(unbatched.len(), 50);
}

/// A missing `archive_path` file inside the local file root yields one
/// non-recoverable `record_error` naming the path, then a clean stream end.
#[tokio::test]
async fn archive_path_missing_file_reports_error() {
    // A canonical directory inside the jail, but the file does not exist.
    let missing = data_path("warcfile.warc")
        .parent()
        .unwrap()
        .join("definitely-not-here.warc");
    let config = pb::ParseWarcConfig {
        archive_path: missing.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let mut client = common::warc_client().await;
    let requests = vec![pb::ParseWarcRequest {
        kind: Some(pb::parse_warc_request::Kind::Config(config)),
    }];
    let mut stream = client
        .parse_warc(tokio_stream::iter(requests))
        .await
        .unwrap()
        .into_inner();
    let mut responses = Vec::new();
    while let Some(resp) = stream.message().await.unwrap() {
        responses.push(resp);
    }
    let outcomes = group_responses(&responses);
    assert!(matches!(
        outcomes.as_slice(),
        [RecordOutcome::Error(error)] if !error.recoverable && error.message.contains("definitely-not-here")
    ));
}

/// A batch size above the byte cap still flushes near the 2 MiB item budget,
/// and all records are returned.
#[tokio::test]
async fn batch_flush_honors_byte_cap() {
    use prost::Message;
    use std::io::Write;

    // Seven records with ~300 KiB WARC headers: each record_start event is
    // roughly 600 KiB (parsed fields plus raw block), so three events fill
    // the 2 MiB batch budget long before the requested count is reached.
    let pad = "A".repeat(300_000);
    let mut data = Vec::new();
    for i in 0..7 {
        write!(
            data,
            "WARC/1.0\r\nWARC-Type: resource\r\nWARC-Record-ID: <urn:uuid:cccccccc-cccc-cccc-cccc-{i:012}>\r\nWARC-Date: 2020-01-01T00:00:00Z\r\nX-Pad: {pad}\r\nContent-Length: 1\r\n\r\nZ\r\n\r\n"
        )
        .unwrap();
    }

    let config = pb::ParseWarcConfig {
        parse_http: Some(false),
        max_header_len: 2 << 20,
        response_batch_size: u32::MAX,
        ..Default::default()
    };
    let mut client = common::warc_client().await;
    let requests = common::warc_requests(&data, 64 << 10, &config);
    let mut stream = client
        .parse_warc(tokio_stream::iter(requests))
        .await
        .unwrap()
        .into_inner();
    let mut responses = Vec::new();
    while let Some(resp) = stream.message().await.unwrap() {
        responses.push(resp);
    }

    assert!(responses.len() > 1, "expected several capped batches, got {} message(s)", responses.len());
    for resp in &responses {
        assert!(
            resp.encoded_len() <= (2 << 20) + 4096,
            "batch exceeds the item budget plus protobuf envelope: {} bytes",
            resp.encoded_len()
        );
    }
    let outcomes = group_responses(&responses);
    assert_eq!(outcomes.len(), 7);
    assert!(outcomes.iter().all(|o| matches!(o, RecordOutcome::Record { .. })));
}

/// Four `ParseWarc` streams multiplexed over a single connection each complete.
#[tokio::test]
async fn concurrent_streams_complete_independently() {
    let client = common::warc_client().await;
    let data = std::fs::read(data_path("warcfile.warc")).unwrap();

    let mut handles = Vec::new();
    for _ in 0..4 {
        let mut client = client.clone();
        let requests = common::warc_requests(&data, 8 << 10, &default_config());
        handles.push(tokio::spawn(async move {
            let mut stream = client
                .parse_warc(tokio_stream::iter(requests))
                .await
                .unwrap()
                .into_inner();
            let mut responses = Vec::new();
            while let Some(resp) = stream.message().await.unwrap() {
                responses.push(resp);
            }
            responses
        }));
    }
    for handle in handles {
        let outcomes = group_responses(&handle.await.unwrap());
        assert_eq!(outcomes.len(), 50);
        assert!(outcomes.iter().all(|o| matches!(o, RecordOutcome::Record { .. })));
    }
}

/// With `stream_detect` disabled, gzip input is parsed as plain WARC and
/// fails framing exactly as a direct iterator run with the same options.
#[tokio::test]
async fn stream_detect_disabled_matches_direct_behavior() {
    let config = pb::ParseWarcConfig {
        parse_http: Some(false),
        stream_detect: Some(false),
        ..Default::default()
    };
    let responses = collect_warc("warcfile.warc.gz", 8 << 10, &config).await;
    let outcomes = group_responses(&responses);

    let reader = std::fs::File::open(data_path("warcfile.warc.gz")).unwrap();
    let mut direct = ArchiveIterator::with_options(reader, direct_options(&config));
    assert!(direct.next().unwrap().is_err(), "direct parse of undetected gzip should fail framing");

    assert!(matches!(
        outcomes.as_slice(),
        [RecordOutcome::Error(error)] if !error.recoverable
    ));
}

/// With `include_payload=false` and `parse_http=true`, `record_end`'s
/// `payload_length` is the content length after HTTP header stripping,
/// matching the crate's parsed `content_length`.
#[tokio::test]
async fn record_end_length_reflects_http_header_stripping() {
    use std::io::Write;

    let http = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\nbody";
    let mut data = Vec::new();
    write!(
        data,
        "WARC/1.0\r\nWARC-Type: response\r\nWARC-Record-ID: <urn:uuid:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa>\r\nWARC-Date: 2020-01-01T00:00:00Z\r\nContent-Type: application/http; msgtype=response\r\nContent-Length: {}\r\n\r\n",
        http.len()
    )
    .unwrap();
    data.extend_from_slice(http);
    data.extend_from_slice(b"\r\n\r\n");

    let config = pb::ParseWarcConfig {
        parse_http: Some(true),
        include_payload: Some(false),
        include_headers: Some(false),
        ..Default::default()
    };
    let mut client = common::warc_client().await;
    let requests = common::warc_requests(&data, 64, &config);
    let mut stream = client
        .parse_warc(tokio_stream::iter(requests))
        .await
        .unwrap()
        .into_inner();
    let mut responses = Vec::new();
    while let Some(resp) = stream.message().await.unwrap() {
        responses.push(resp);
    }
    // No payload chunks are streamed with include_payload=false, so the
    // contiguity assertions in group_responses do not apply here.
    let mut content_length = None;
    let mut payload_length = None;
    common::for_each_event(&responses, |resp| match resp.kind.as_ref().unwrap() {
        pb::parse_warc_response::Kind::RecordStart(start) => {
            content_length = Some(start.metadata.as_ref().unwrap().content_length);
        }
        pb::parse_warc_response::Kind::RecordEnd(end) => {
            payload_length = Some(end.payload_length);
        }
        pb::parse_warc_response::Kind::RecordError(e) => panic!("unexpected record_error: {}", e.message),
        _ => {}
    });
    assert_eq!(payload_length, Some(4), "payload_length should be the HTTP-stripped body length");
    assert_eq!(content_length, Some(4));
}

/// Batched record events are flushed when the upload stream goes idle.
#[tokio::test]
async fn batched_record_delivered_while_upload_idle() {
    let record = b"WARC/1.0\r\nWARC-Type: resource\r\nWARC-Record-ID: <urn:uuid:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa>\r\nWARC-Date: 2020-01-01T00:00:00Z\r\nContent-Length: 4\r\n\r\nbody\r\n\r\n";
    let config = pb::ParseWarcConfig {
        parse_http: Some(false),
        response_batch_size: 64,
        ..Default::default()
    };
    let mut client = common::warc_client().await;
    let (req_tx, req_rx) = tokio::sync::mpsc::channel::<pb::ParseWarcRequest>(4);
    for request in common::warc_requests(record, record.len(), &config) {
        req_tx.send(request).await.unwrap();
    }
    let mut stream = client
        .parse_warc(tokio_stream::wrappers::ReceiverStream::new(req_rx))
        .await
        .unwrap()
        .into_inner();

    let first = tokio::time::timeout(std::time::Duration::from_secs(10), stream.message())
        .await
        .expect("batched events were withheld while the parser waited for more input")
        .unwrap()
        .unwrap();
    let mut events = Vec::new();
    common::for_each_event(std::slice::from_ref(&first), |event| events.push(event.clone()));
    assert!(
        matches!(events.last().and_then(|e| e.kind.as_ref()), Some(pb::parse_warc_response::Kind::RecordEnd(_))),
        "expected the complete record sequence, got {events:?}"
    );

    drop(req_tx);
    while stream.message().await.unwrap().is_some() {}
}

/// Partial payload chunks are flushed when the upload stream goes idle.
#[rstest]
#[case::plain(false, false)]
#[case::gzip(false, true)]
#[case::http(true, false)]
#[tokio::test]
async fn partial_payload_delivered_while_upload_idle(
    #[values(0, 64)] response_batch_size: u32,
    #[case] http: bool,
    #[case] gzip: bool,
) {
    use std::io::Write;

    let payload = vec![b'x'; 128 << 10];
    let (record_type, http_headers) = if http {
        ("response", format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", payload.len()))
    } else {
        ("resource", String::new())
    };
    let content_type = if http { "Content-Type: application/http\r\n" } else { "" };
    let mut prefix = format!(
        "WARC/1.0\r\nWARC-Type: {record_type}\r\n{content_type}Content-Length: {}\r\n\r\n{http_headers}",
        http_headers.len() + payload.len()
    )
    .into_bytes();
    prefix.extend_from_slice(&payload[..8 << 10]);
    let mut rest = payload[8 << 10..].to_vec();
    rest.extend_from_slice(b"\r\n\r\n");
    if gzip {
        for part in [&mut prefix, &mut rest] {
            let mut writer = fastwarc::stream_io::gzip::GzipWriter::new(Vec::new());
            writer.write_all(part).unwrap();
            *part = writer.into_inner().unwrap();
        }
    }
    let config = pb::ParseWarcConfig {
        parse_http: Some(http),
        payload_chunk_size: 64 << 10,
        response_batch_size,
        ..Default::default()
    };
    let mut client = common::warc_client().await;
    let (req_tx, req_rx) = tokio::sync::mpsc::channel(4);
    for request in common::warc_requests(&prefix, prefix.len(), &config) {
        req_tx.send(request).await.unwrap();
    }
    let mut stream = client
        .parse_warc(tokio_stream::wrappers::ReceiverStream::new(req_rx))
        .await
        .unwrap()
        .into_inner();
    let mut responses = Vec::new();
    let mut payload_bytes = 0;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while payload_bytes < 8 << 10 {
            let response = stream.message().await.unwrap().unwrap();
            common::for_each_event(std::slice::from_ref(&response), |event| {
                if let Some(pb::parse_warc_response::Kind::PayloadChunk(chunk)) = &event.kind {
                    payload_bytes += chunk.data.len();
                }
            });
            responses.push(response);
        }
    })
    .await
    .expect("partial payload was withheld while waiting for more upload input");
    assert_eq!(payload_bytes, 8 << 10);

    req_tx
        .send(pb::ParseWarcRequest {
            kind: Some(pb::parse_warc_request::Kind::Chunk(rest.into())),
        })
        .await
        .unwrap();
    drop(req_tx);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while let Some(response) = stream.message().await.unwrap() {
            responses.push(response);
        }
    })
    .await
    .expect("parser failed to finish after upload was closed");

    let outcomes = group_responses(&responses);
    let records = records_only(&outcomes);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].1, payload);
    assert_eq!(records[0].2.payload_length, payload.len() as u64);
    assert_eq!(records[0].0.http_parsed, http);
}
