//! `UpdateDownloader::download_verified` hashes the body as it streams in: the SHA-256 it
//! compares must be that of the whole body, whatever pieces it arrives in, so the FIPS
//! 180-2 test vectors pass when split across the 64-byte block and padding boundaries.

use crate::common::{
    HARNESS_WAIT_LIMIT, TestServer, assert_directory_entries, client, http_response,
};
use emusync_data_updates::{UpdateDownloader, UpdateError};
use tempfile::tempdir;

/// FIPS 180-2, appendix B.1: "abc".
const ABC_SHA256: [u8; 32] = [
    0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae, 0x22, 0x23,
    0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61, 0xf2, 0x00, 0x15, 0xad,
];
/// FIPS 180-2, appendix B.2: a 56-byte message, whose padding needs a second block.
const TWO_BLOCK_MESSAGE: &[u8] = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
const TWO_BLOCK_MESSAGE_SHA256: [u8; 32] = [
    0x24, 0x8d, 0x6a, 0x61, 0xd2, 0x06, 0x38, 0xb8, 0xe5, 0xc0, 0x26, 0x93, 0x0c, 0x3e, 0x60, 0x39,
    0xa3, 0x3c, 0xe4, 0x59, 0x64, 0xff, 0x21, 0x67, 0xf6, 0xec, 0xed, 0xd4, 0x19, 0xdb, 0x06, 0xc1,
];
/// FIPS 180-2, appendix B.3: one million repetitions of "a".
const MILLION_A_LENGTH_BYTES: usize = 1_000_000;
const MILLION_A_SHA256: [u8; 32] = [
    0xcd, 0xc7, 0x6e, 0x5c, 0x99, 0x14, 0xfb, 0x92, 0x81, 0xa1, 0xc7, 0xe2, 0x84, 0xd7, 0x3e, 0x67,
    0xf1, 0x80, 0x9a, 0x48, 0xa4, 0x97, 0x20, 0x0e, 0x04, 0x6d, 0x39, 0xcc, 0xc7, 0x11, 0x2c, 0xd0,
];

/// Chunk sizes around the SHA-256 block (64 bytes) and its padding limit (55 bytes),
/// repeated until the body ends.
const UNEVEN_CHUNK_SIZES_BYTES: [usize; 10] = [1, 55, 56, 63, 64, 65, 127, 129, 4095, 65_537];

/// A `Transfer-Encoding: chunked` response carrying `content` in chunks of the given
/// sizes, cycled, so the client receives it in those pieces.
fn chunked_response(content: &[u8], chunk_sizes_bytes: &[usize]) -> Vec<u8> {
    let mut body = Vec::new();
    let mut remaining = content;
    for chunk_size_bytes in chunk_sizes_bytes.iter().cycle() {
        if remaining.is_empty() {
            break;
        }
        let (chunk, rest) = remaining.split_at((*chunk_size_bytes).min(remaining.len()));
        body.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        body.extend_from_slice(chunk);
        body.extend_from_slice(b"\r\n");
        remaining = rest;
    }
    body.extend_from_slice(b"0\r\n\r\n");
    http_response(
        "200 OK",
        &[("Transfer-Encoding", "chunked"), ("Connection", "close")],
        &body,
    )
}

/// Downloads `content`, sent in `chunk_sizes_bytes` pieces, verified against
/// `expected_sha256` into an empty directory; returns the result and the directory.
async fn download_in_chunks(
    content: Vec<u8>,
    chunk_sizes_bytes: &[usize],
    expected_sha256: [u8; 32],
) -> (Result<(), UpdateError>, tempfile::TempDir) {
    let response = chunked_response(&content, chunk_sizes_bytes);
    let server = TestServer::bind();
    let url = server.url("/file");
    let server_task =
        server.spawn(move |mut connection| async move { connection.write_all(&response).await });
    let dir = tempdir().expect("create update tempdir");
    let destination = dir.path().join("update.AppImage");

    let result = tokio::time::timeout(
        HARNESS_WAIT_LIMIT,
        UpdateDownloader::new(client()).download_verified(
            &url,
            &destination,
            expected_sha256,
            |_| {},
        ),
    )
    .await
    .expect("the download ends within the harness limit");
    server_task.finish().await;
    (result, dir)
}

#[tokio::test]
async fn a_verified_download_matches_the_fips_180_2_vectors_whatever_pieces_it_arrives_in() {
    /// Name, body, chunk sizes cycled over the body, and the body's SHA-256.
    type HashCase = (&'static str, Vec<u8>, &'static [usize], [u8; 32]);
    let cases: [HashCase; 5] = [
        ("abc, one byte per chunk", b"abc".to_vec(), &[1], ABC_SHA256),
        (
            "56 bytes split at the padding limit",
            TWO_BLOCK_MESSAGE.to_vec(),
            &[55, 1],
            TWO_BLOCK_MESSAGE_SHA256,
        ),
        (
            "56 bytes, one byte then the rest",
            TWO_BLOCK_MESSAGE.to_vec(),
            &[1, 55],
            TWO_BLOCK_MESSAGE_SHA256,
        ),
        (
            "56 bytes, one byte per chunk",
            TWO_BLOCK_MESSAGE.to_vec(),
            &[1],
            TWO_BLOCK_MESSAGE_SHA256,
        ),
        (
            "one million a, uneven chunks",
            vec![b'a'; MILLION_A_LENGTH_BYTES],
            &UNEVEN_CHUNK_SIZES_BYTES,
            MILLION_A_SHA256,
        ),
    ];

    for (case, content, chunk_sizes_bytes, expected_sha256) in cases {
        let (result, dir) =
            download_in_chunks(content.clone(), chunk_sizes_bytes, expected_sha256).await;

        result.unwrap_or_else(|error| panic!("{case}: expected the download to verify: {error}"));
        assert_eq!(
            std::fs::read(dir.path().join("update.AppImage")).expect("read destination"),
            content,
            "{case}"
        );
        assert_directory_entries(dir.path(), &["update.AppImage"]);
    }
}

#[tokio::test]
async fn a_verified_download_in_uneven_chunks_whose_hash_differs_in_one_bit_is_refused() {
    let mut expected_sha256 = MILLION_A_SHA256;
    expected_sha256[31] ^= 0x01;

    let (result, dir) = download_in_chunks(
        vec![b'a'; MILLION_A_LENGTH_BYTES],
        &UNEVEN_CHUNK_SIZES_BYTES,
        expected_sha256,
    )
    .await;

    assert!(
        matches!(result, Err(UpdateError::Verification(_))),
        "{result:?}"
    );
    assert_directory_entries(dir.path(), &[]);
}
