//! Integrity of content-addressed input.
//!
//! Content fetched by CID from a content server is checked against that CID before it is stored,
//! cached or used, because the outputs derived from it are stored under keys built from the same
//! CID and reused by later conversions. The CID is recomputed here from the bytes the way
//! Decentraland content servers produce it:
//!
//! - `Qm...` (CIDv0), in either of two forms: the bare SHA-256 multihash of the whole file (what
//!   the current `@dcl/hashing` `hashV0` produces), or the IPFS UnixFS DAG-PB file tree with
//!   256 KiB chunks and a SHA-256 multihash (what `ipfs add` prints).
//! - `ba...` (CIDv1, base32 lower): a file of at most one chunk is one raw leaf (`bafkrei...`);
//!   a larger file is a balanced UnixFS DAG-PB tree (`bafybei...`) of raw leaves, at most 174
//!   children per node.
//!
//! Written from the public IPFS CID, multihash and UnixFS specifications, and checked against
//! `ipfs add` output and an independent encoder (see the tests). No dependency beyond the
//! crate's own SHA-256.

use crate::hashes::sha256;
use anyhow::Result;

/// Bytes of file data in one UnixFS leaf.
const CHUNK_SIZE: usize = 262_144;

/// Links in one interior UnixFS node.
const MAX_CHILDREN: usize = 174;

const BASE58: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
const BASE32: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

const CODEC_RAW: u8 = 0x55;
const CODEC_DAG_PB: u8 = 0x70;

/// One node of the file tree being hashed.
struct Node {
    /// The node's CID bytes: a bare multihash (CIDv0) or version, codec and multihash (CIDv1).
    cid: Vec<u8>,
    /// Bytes of file data under the node.
    file_size: u64,
    /// Bytes of the node's block plus every block below it.
    tsize: u64,
}

fn put_varint(buf: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            buf.push(byte);
            return;
        }
        buf.push(byte | 0x80);
    }
}

fn multihash(digest: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(34);
    out.extend_from_slice(&[0x12, 0x20]);
    out.extend_from_slice(digest);
    out
}

fn cid_v1_bytes(codec: u8, digest: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(36);
    out.extend_from_slice(&[0x01, codec]);
    out.extend_from_slice(&multihash(digest));
    out
}

fn base32_lower(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len() * 8 / 5 + 2);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for &byte in data {
        acc = (acc << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(char::from(BASE32[((acc >> bits) & 31) as usize]));
        }
        acc &= (1 << bits) - 1;
    }
    if bits > 0 {
        out.push(char::from(BASE32[((acc << (5 - bits)) & 31) as usize]));
    }
    out
}

fn base58(data: &[u8]) -> String {
    let zeros = data.iter().take_while(|b| **b == 0).count();
    // Little-endian base-58 digits of the number the remaining bytes spell.
    let mut digits: Vec<u8> = Vec::new();
    for &byte in &data[zeros..] {
        let mut carry = u32::from(byte);
        for digit in digits.iter_mut() {
            carry += u32::from(*digit) << 8;
            *digit = (carry % 58) as u8;
            carry /= 58;
        }
        while carry > 0 {
            digits.push((carry % 58) as u8);
            carry /= 58;
        }
    }
    let mut out = String::with_capacity(zeros + digits.len());
    out.extend(std::iter::repeat_n('1', zeros));
    out.extend(
        digits
            .iter()
            .rev()
            .map(|d| char::from(BASE58[usize::from(*d)])),
    );
    out
}

/// The UnixFS `Data` message of a file leaf: type File, the bytes (omitted when empty), size.
fn unixfs_leaf(chunk: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(chunk.len() + 16);
    out.extend_from_slice(&[0x08, 0x02]);
    if !chunk.is_empty() {
        out.push(0x12);
        put_varint(&mut out, chunk.len() as u64);
        out.extend_from_slice(chunk);
    }
    out.push(0x18);
    put_varint(&mut out, chunk.len() as u64);
    out
}

/// The UnixFS `Data` message of a file node that links to `children`.
fn unixfs_interior(total: u64, children: &[Node]) -> Vec<u8> {
    let mut out = vec![0x08, 0x02, 0x18];
    put_varint(&mut out, total);
    for child in children {
        out.push(0x20);
        put_varint(&mut out, child.file_size);
    }
    out
}

/// A DAG-PB block: the links (unnamed) first, then the UnixFS data.
fn pb_node(data: &[u8], links: &[Node]) -> Vec<u8> {
    let mut out = Vec::new();
    for link in links {
        let mut body = vec![0x0a];
        put_varint(&mut body, link.cid.len() as u64);
        body.extend_from_slice(&link.cid);
        body.extend_from_slice(&[0x12, 0x00, 0x18]);
        put_varint(&mut body, link.tsize);
        out.push(0x12);
        put_varint(&mut out, body.len() as u64);
        out.extend_from_slice(&body);
    }
    out.push(0x0a);
    put_varint(&mut out, data.len() as u64);
    out.extend_from_slice(data);
    out
}

/// A parent over `children`, its CID built from the block digest by `make_cid`.
fn interior(children: &[Node], make_cid: fn(&[u8; 32]) -> Vec<u8>) -> Node {
    let file_size: u64 = children.iter().map(|c| c.file_size).sum();
    let block = pb_node(&unixfs_interior(file_size, children), children);
    Node {
        cid: make_cid(&sha256(&block)),
        file_size,
        tsize: block.len() as u64 + children.iter().map(|c| c.tsize).sum::<u64>(),
    }
}

/// Balanced reduction: levels of at most `MAX_CHILDREN` children until one node is left.
fn reduce(mut nodes: Vec<Node>, make_cid: fn(&[u8; 32]) -> Vec<u8>) -> Node {
    while nodes.len() > 1 {
        nodes = nodes
            .chunks(MAX_CHILDREN)
            .map(|batch| interior(batch, make_cid))
            .collect();
    }
    nodes.remove(0)
}

fn dag_pb_cid_v1(digest: &[u8; 32]) -> Vec<u8> {
    cid_v1_bytes(CODEC_DAG_PB, digest)
}

/// The CIDv1 string of `data`: one raw leaf up to a chunk, a DAG-PB tree of raw leaves above.
pub fn hash_v1(data: &[u8]) -> String {
    if data.len() <= CHUNK_SIZE {
        return format!("b{}", base32_lower(&cid_v1_bytes(CODEC_RAW, &sha256(data))));
    }
    let leaves: Vec<Node> = data
        .chunks(CHUNK_SIZE)
        .map(|chunk| Node {
            cid: cid_v1_bytes(CODEC_RAW, &sha256(chunk)),
            file_size: chunk.len() as u64,
            tsize: chunk.len() as u64,
        })
        .collect();
    format!("b{}", base32_lower(&reduce(leaves, dag_pb_cid_v1).cid))
}

fn v0_leaf(chunk: &[u8]) -> Node {
    let block = pb_node(&unixfs_leaf(chunk), &[]);
    Node {
        cid: multihash(&sha256(&block)),
        file_size: chunk.len() as u64,
        tsize: block.len() as u64,
    }
}

/// The CIDv0 string `ipfs add` prints for `data`: a UnixFS DAG-PB tree whose leaves are
/// DAG-PB blocks, even for a file of one chunk.
pub fn hash_v0_unixfs(data: &[u8]) -> String {
    let root = if data.len() <= CHUNK_SIZE {
        v0_leaf(data)
    } else {
        reduce(data.chunks(CHUNK_SIZE).map(v0_leaf).collect(), multihash)
    };
    base58(&root.cid)
}

/// The CIDv0 string of the bare SHA-256 multihash of `data`, with no UnixFS wrapping.
pub fn hash_v0_sha256(data: &[u8]) -> String {
    base58(&multihash(&sha256(data)))
}

/// Whether `s` has the shape of a CIDv0 (`Qm` and 44 base-58 characters) or a base32 CIDv1
/// (`ba` and lowercase base32), and is short enough to be a file name component.
pub fn is_canonical_cid(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 100 {
        return false;
    }
    let v0 =
        bytes.len() == 46 && s.starts_with("Qm") && bytes[2..].iter().all(|b| BASE58.contains(b));
    let v1 = s.starts_with("ba")
        && bytes.len() >= 58
        && bytes[2..]
            .iter()
            .all(|b| matches!(b, b'a'..=b'z' | b'2'..=b'7'));
    v0 || v1
}

/// Whether `data` is the content `expected` names. Anything that is not a canonical `Qm...` or
/// `ba...` CID names nothing and never matches.
pub fn verify_hash(data: &[u8], expected: &str) -> bool {
    if !is_canonical_cid(expected) {
        return false;
    }
    if expected.starts_with("Qm") {
        if hash_v0_sha256(data) == expected {
            !is_unixfs_file_block(data)
        } else {
            hash_v0_unixfs(data) == expected
        }
    } else {
        hash_v1(data) == expected
    }
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *buf.get(*pos)?;
        *pos += 1;
        if shift >= 64 {
            return None;
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
        shift += 7;
    }
}

fn read_len_delimited<'a>(buf: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let len = usize::try_from(read_varint(buf, pos)?).ok()?;
    let end = pos.checked_add(len)?;
    let field = buf.get(*pos..end)?;
    *pos = end;
    Some(field)
}

/// Whether `block` is, byte for byte, a DAG-PB node (links, then data) whose data is a UnixFS
/// message of type Raw or File: the wrapper `ipfs add` makes around a one-chunk file, or the
/// link block that roots a larger one. Such a block hashes to the file's `Qm` id as a bare
/// SHA-256, but it is not the file, so it must not pass for it. The decoder is strict: any byte
/// that does not fit the encoding makes the answer "no", which is what ordinary files (GLB,
/// PNG, JSON, scripts, text) do from their first bytes.
fn is_unixfs_file_block(block: &[u8]) -> bool {
    unixfs_file_message(block).is_some()
}

fn unixfs_file_message(block: &[u8]) -> Option<()> {
    let mut pos = 0;
    let mut message: Option<&[u8]> = None;
    while pos < block.len() {
        match read_varint(block, &mut pos)? {
            0x12 if message.is_none() => {
                read_len_delimited(block, &mut pos)?;
            }
            0x0a if message.is_none() => message = Some(read_len_delimited(block, &mut pos)?),
            _ => return None,
        }
    }
    let message = message?;
    let mut pos = 0;
    let mut kind = None;
    while pos < message.len() {
        let tag = read_varint(message, &mut pos)?;
        match tag & 7 {
            0 => {
                let value = read_varint(message, &mut pos)?;
                if tag >> 3 == 1 {
                    kind = Some(value);
                }
            }
            2 => {
                read_len_delimited(message, &mut pos)?;
            }
            _ => return None,
        }
    }
    matches!(kind, Some(0 | 2)).then_some(())
}

/// Whether `host` (a host, or host and port, as `url_host` returns) is this machine: `localhost`
/// or a loopback address (127.0.0.0/8, `::1`).
pub fn is_loopback_host(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        Some(inner) => inner.split(']').next().unwrap_or(""),
        None => host.split(':').next().unwrap_or(""),
    };
    name.eq_ignore_ascii_case("localhost")
        || name
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// The one place preview ids are decided. A preview id (`b64-` and base64, a path on a local
/// preview server, not a CID) names no content, so it is accepted unverified only when `host` is this
/// machine; from any other host it is refused. A canonical CID is never decided here: it is
/// always verified. A catalyst on a loopback address is covered by the same rule: it serves
/// no preview ids, since a deployment's content hashes are CIDs. A preview server reached by
/// another address (a container host address, `host.docker.internal`) is refused.
#[cfg(not(target_arch = "wasm32"))]
pub fn preview_id_accepted(id: &str, host: &str) -> bool {
    let Some(rest) = id.strip_prefix("b64-") else {
        return false;
    };
    let base64 = !rest.is_empty()
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='));
    base64 && crate::gltf::base64_decode(rest).is_some() && is_loopback_host(host)
}

#[cfg(target_arch = "wasm32")]
pub fn preview_id_accepted(_id: &str, _host: &str) -> bool {
    false
}

/// Whether bytes read from an operator's own local store may stand for `id`: a canonical CID
/// must match; any other id (a preview id) is taken as given.
pub fn local_bytes_ok(data: &[u8], id: &str) -> bool {
    !is_canonical_cid(id) || verify_hash(data, id)
}

/// The host (and port) of an absolute URL, for messages.
pub fn url_host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host)
}

/// Origins (host and port) of in-process test servers whose content the unit tests of other
/// modules serve under made-up ids. Nothing outside test builds can add to it.
#[cfg(test)]
static TRUSTED_TEST_ORIGINS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Exempts `origin` (`host:port`) from the check, for test servers that serve fixtures under
/// made-up ids. Tests of the check itself serve from an origin that is not listed.
#[cfg(test)]
pub(crate) fn trust_origin_in_tests(origin: &str) {
    TRUSTED_TEST_ORIGINS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(origin.to_string());
}

/// Content that is not what its id names, or an id that names no content: the typed error of
/// `ensure_matches`, which callers find with `downcast_ref` through an `anyhow` chain.
#[derive(Debug)]
pub struct ContentMismatch(String);

impl ContentMismatch {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl std::fmt::Display for ContentMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ContentMismatch {}

/// Ok when `data`, fetched from `source_url`, is the content `cid` names. A mismatch is an
/// error naming the CID and the host; the caller drops the bytes.
pub fn ensure_matches(data: &[u8], cid: &str, source_url: &str) -> Result<()> {
    #[cfg(test)]
    {
        let trusted = TRUSTED_TEST_ORIGINS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|origin| origin == url_host(source_url));
        if trusted {
            return Ok(());
        }
    }
    if !is_canonical_cid(cid) {
        if preview_id_accepted(cid, url_host(source_url)) {
            return Ok(());
        }
        return Err(ContentMismatch::new(format!(
            "content id {cid:?} from {} is not a CID (Qm... or ba...); refusing its bytes",
            url_host(source_url)
        ))
        .into());
    }
    if verify_hash(data, cid) {
        return Ok(());
    }
    Err(ContentMismatch::new(format!(
        "content {cid} from {} does not match its CID ({} bytes received); refusing it",
        url_host(source_url),
        data.len()
    ))
    .into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn base_encoders_known_answers() {
        assert_eq!(base32_lower(b""), "");
        assert_eq!(base32_lower(b"f"), "my");
        assert_eq!(base32_lower(b"fo"), "mzxq");
        assert_eq!(base32_lower(b"foobar"), "mzxw6ytboi");
        assert_eq!(base58(b"hello world"), "StV1DL6CwTryKyV");
        assert_eq!(base58(&[0, 0, 1]), "112");
        assert_eq!(base58(b""), "");
    }

    #[test]
    fn varints() {
        let enc = |v| {
            let mut b = Vec::new();
            put_varint(&mut b, v);
            b
        };
        assert_eq!(enc(0), [0x00]);
        assert_eq!(enc(127), [0x7f]);
        assert_eq!(enc(128), [0x80, 0x01]);
        assert_eq!(enc(300), [0xac, 0x02]);
    }

    #[test]
    fn cidv0_unixfs_matches_ipfs_add() {
        assert_eq!(
            hash_v0_unixfs(b""),
            "QmbFMke1KXqnYyBBWxB74N4c5SBnJMVAiMNRcGu6x1AwQH"
        );
        assert_eq!(
            hash_v0_unixfs(b"hello world"),
            "Qmf412jQZiuVUtdgnB36FXFX7xg5V6KEbSJ4dpQuhkLyfD"
        );
        assert_eq!(
            hash_v0_unixfs(b"hello world\n"),
            "QmT78zSuBmuS4z925WZfrqQ1qHaJ56DQaTfyMUF7F8ff5o"
        );
    }

    #[test]
    fn cidv0_unixfs_multi_chunk() {
        assert_eq!(
            hash_v0_unixfs(&pattern(CHUNK_SIZE)),
            "QmeqfRyS3vkku7n6krqC3DgGMex3x2sCpSeKMDmrG13QQq"
        );
        assert_eq!(
            hash_v0_unixfs(&pattern(CHUNK_SIZE + 1)),
            "QmUSjGawaz4ptvREcMKSMJneWCa5j8dAz2wSAAvHtW2rnB"
        );
        assert_eq!(
            hash_v0_unixfs(&pattern(CHUNK_SIZE * 3)),
            "QmSuzytMNMmTQC6hL7FG7CtoqWKoZpDiMHbcGeoDakJvAg"
        );
        assert_eq!(
            hash_v0_unixfs(&vec![0x42u8; 300_000]),
            "QmSHyrSCnisHvF5rhnC6akDk2tiAjnRwCsqF5Vy1B6q252"
        );
        assert_eq!(
            hash_v0_unixfs(&pattern(CHUNK_SIZE * (MAX_CHILDREN + 1))),
            "Qmbp67kThKoJFnWu7pUgwCu81WttemMnD13oG4uj9DiY5E"
        );
    }

    #[test]
    fn cidv0_sha256_known_answers() {
        assert_eq!(
            hash_v0_sha256(b""),
            "QmdfTbBqBPQ7VNxZEYEj14VmRuZBkqFbiwReogJgS1zR1n"
        );
        assert_eq!(
            hash_v0_sha256(b"hello world"),
            "QmaozNR7DZHQK1ZcU9p7QdrshMvXqWK6gpu5rmrkPdT3L4"
        );
    }

    #[test]
    fn cidv1_single_chunk_is_a_raw_leaf() {
        assert_eq!(
            hash_v1(b""),
            "bafkreihdwdcefgh4dqkjv67uzcmw7ojee6xedzdetojuzjevtenxquvyku"
        );
        assert_eq!(
            hash_v1(b"hello world"),
            "bafkreifzjut3te2nhyekklss27nh3k72ysco7y32koao5eei66wof36n5e"
        );
        assert_eq!(
            hash_v1(&vec![0xAAu8; CHUNK_SIZE]),
            "bafkreiedjfv4w7cq3dpo7istri6ls4zqk7hkx6jfust42tukf2lwsxlrai"
        );
    }

    #[test]
    fn cidv1_multi_chunk_is_a_dag_pb_tree() {
        assert_eq!(
            hash_v1(&vec![0x42u8; 300_000]),
            "bafybeihf7ftuntt5xwvfml2yod5uvp4yzgybf3ocdtlb4orpkpfw4bp5z4"
        );
        assert_eq!(
            hash_v1(&pattern(CHUNK_SIZE + 1)),
            "bafybeiexg2oqkfnj56l7fcmawswqbijt5shq4b5rg6a546uwpkqqzwjioi"
        );
        assert_eq!(
            hash_v1(&pattern(CHUNK_SIZE * 3)),
            "bafybeicegnbn4hjmnntrkcxr2z2vc7cglx5xrfvbxbolwmknn7hgnre3ke"
        );
    }

    #[test]
    fn cidv1_tree_edges_at_174_chunks() {
        // The last one-level tree, and the first file that needs a second level.
        assert_eq!(
            hash_v1(&pattern(CHUNK_SIZE * MAX_CHILDREN)),
            "bafybeihpe5snhzneq7xs53nivmsopto5lrogo3wjynauqylqeym5a3irbm"
        );
        assert_eq!(
            hash_v1(&pattern(CHUNK_SIZE * MAX_CHILDREN + 1)),
            "bafybeib4y7ghw2rq7bracc4xwtxrbzo7cfvagdpte2tmrkgwl6dyard3cm"
        );
    }

    #[test]
    fn empty_file_verifies_under_both_qm_forms() {
        assert!(verify_hash(
            b"",
            "QmbFMke1KXqnYyBBWxB74N4c5SBnJMVAiMNRcGu6x1AwQH"
        ));
        assert!(verify_hash(
            b"",
            "QmdfTbBqBPQ7VNxZEYEj14VmRuZBkqFbiwReogJgS1zR1n"
        ));
        assert!(!verify_hash(
            b"x",
            "QmbFMke1KXqnYyBBWxB74N4c5SBnJMVAiMNRcGu6x1AwQH"
        ));
    }

    #[test]
    fn cidv1_two_level_tree() {
        assert_eq!(
            hash_v1(&pattern(175 * CHUNK_SIZE + 7)),
            "bafybeihh7afuh5inawukv67gg6vxlpvb3zgw6rkpw7tymous2idoydpxpi"
        );
    }

    #[test]
    fn verify_accepts_matching_bytes_of_every_shape() {
        for (data, cid) in [
            (
                b"".to_vec(),
                "bafkreihdwdcefgh4dqkjv67uzcmw7ojee6xedzdetojuzjevtenxquvyku",
            ),
            (
                b"hello world".to_vec(),
                "bafkreifzjut3te2nhyekklss27nh3k72ysco7y32koao5eei66wof36n5e",
            ),
            (
                b"hello world".to_vec(),
                "Qmf412jQZiuVUtdgnB36FXFX7xg5V6KEbSJ4dpQuhkLyfD",
            ),
            (
                b"hello world".to_vec(),
                "QmaozNR7DZHQK1ZcU9p7QdrshMvXqWK6gpu5rmrkPdT3L4",
            ),
            (
                b"".to_vec(),
                "QmbFMke1KXqnYyBBWxB74N4c5SBnJMVAiMNRcGu6x1AwQH",
            ),
            (
                pattern(CHUNK_SIZE * 3),
                "QmSuzytMNMmTQC6hL7FG7CtoqWKoZpDiMHbcGeoDakJvAg",
            ),
            (
                pattern(CHUNK_SIZE * 3),
                "bafybeicegnbn4hjmnntrkcxr2z2vc7cglx5xrfvbxbolwmknn7hgnre3ke",
            ),
        ] {
            assert!(verify_hash(&data, cid), "{cid}");
        }
    }

    #[test]
    fn verify_refuses_other_bytes() {
        let v1 = "bafkreifzjut3te2nhyekklss27nh3k72ysco7y32koao5eei66wof36n5e";
        let v0 = "Qmf412jQZiuVUtdgnB36FXFX7xg5V6KEbSJ4dpQuhkLyfD";
        assert!(!verify_hash(b"hello world!", v1));
        assert!(!verify_hash(b"", v1));
        assert!(!verify_hash(b"hello world!", v0));
        assert!(!verify_hash(b"", v0));
        let tree = "bafybeicegnbn4hjmnntrkcxr2z2vc7cglx5xrfvbxbolwmknn7hgnre3ke";
        let mut flipped = pattern(CHUNK_SIZE * 3);
        flipped[CHUNK_SIZE + 5] ^= 1;
        assert!(!verify_hash(&flipped, tree));
        assert!(!verify_hash(&pattern(CHUNK_SIZE * 3 - 1), tree));
        assert!(!verify_hash(&pattern(CHUNK_SIZE * 3 + 1), tree));
        // A tree CID names the whole file, never a single chunk's bytes.
        assert!(!verify_hash(&pattern(CHUNK_SIZE), tree));
    }

    #[test]
    fn verify_refuses_ids_that_are_not_canonical_cids() {
        for id in [
            "",
            "payload",
            "z2foobar",
            "Qmshort",
            "bashort",
            "Qm/../etc/passwd",
            "ba/../etc/passwd",
            "Qm\0evil",
            "QmaozNR7DZHQK1ZcU9p7QdrshMvXqWK6gpu5rmrkPdT3L40",
            "QmaozNR7DZHQK1ZcU9p7QdrshMvXqWK6gpu5rmrkPdT3L",
            "QmaozNR7DZHQK1ZcU9p7QdrshMvXqWK6gpu5rmrkPdT3l0",
            "bafkreifzjut3te2nhyekklss27nh3k72ysco7y32koao5eei66wof36n5E",
            "BAFKREIFZJUT3TE2NHYEKKLSS27NH3K72YSCO7Y32KOAO5EEI66WOF36N5E",
            "bafkreifzjut3te2nhyekklss27nh3k72ysco7y32koao5eei66wof36n51",
        ] {
            assert!(!is_canonical_cid(id), "{id:?}");
            assert!(!verify_hash(b"hello world", id), "{id:?}");
        }
        // The right shape is not enough: a different digest still refuses.
        assert!(!verify_hash(
            b"hello world",
            "bafkreifzjut3te2nhyekklss27nh3k72ysco7y32koao5eei66wof36n5a"
        ));
        assert!(!verify_hash(
            b"hello world",
            "QmaozNR7DZHQK1ZcU9p7QdrshMvXqWK6gpu5rmrkPdAAAA"
        ));
    }

    #[test]
    fn url_hosts() {
        assert_eq!(
            url_host("https://peer.example/content/contents/x"),
            "peer.example"
        );
        assert_eq!(
            url_host("http://u:p@h.example:8080/c?q=1"),
            "h.example:8080"
        );
        assert_eq!(url_host("h.example/c"), "h.example");
    }

    #[test]
    fn mismatch_error_names_cid_and_host_only() {
        let err = ensure_matches(
            b"tampered",
            "bafkreifzjut3te2nhyekklss27nh3k72ysco7y32koao5eei66wof36n5e",
            "https://u:secret@peer.example/content/contents/bafkreifzjut3te2nhyekklss27nh3k72ysco7y32koao5eei66wof36n5e",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("bafkreifzjut3te2nhyekklss27nh3k72ysco7y32koao5eei66wof36n5e"));
        assert!(err.contains("peer.example"), "{err}");
        assert!(!err.contains("secret"), "{err}");
        assert!(ensure_matches(b"hello world", "payload", "http://h/x").is_err());
        assert!(ensure_matches(
            b"hello world",
            "bafkreifzjut3te2nhyekklss27nh3k72ysco7y32koao5eei66wof36n5e",
            "http://h/x"
        )
        .is_ok());
    }
    #[test]
    fn bare_sha256_qm_ids_refuse_the_unixfs_blocks_but_take_ordinary_bytes() {
        // The wrapper block of a one-chunk file hashes to the file's Qm id.
        let file = b"one chunk of file data".to_vec();
        let id = hash_v0_unixfs(&file);
        let wrapper = pb_node(&unixfs_leaf(&file), &[]);
        assert_eq!(hash_v0_sha256(&wrapper), id);
        assert!(verify_hash(&file, &id));
        assert!(!verify_hash(&wrapper, &id));

        // So does the root link block of a multi-chunk file.
        let big = pattern(CHUNK_SIZE * 3);
        let big_id = hash_v0_unixfs(&big);
        let leaves: Vec<Node> = big.chunks(CHUNK_SIZE).map(v0_leaf).collect();
        let root = pb_node(&unixfs_interior(big.len() as u64, &leaves), &leaves);
        assert_eq!(hash_v0_sha256(&root), big_id);
        assert!(verify_hash(&big, &big_id));
        assert!(!verify_hash(&root, &big_id));

        // Ordinary bytes under their bare SHA-256 id are accepted.
        let ordinary: [&[u8]; 6] = [
            b"hello world",
            b"",
            b"glTF\x02\x00\x00\x00 binary glb header",
            b"\x89PNG\r\n\x1a\n image bytes",
            br#"{"type":"scene","content":[]}"#,
            b"export function main() {}\n",
        ];
        for bytes in ordinary {
            assert!(verify_hash(bytes, &hash_v0_sha256(bytes)), "{bytes:?}");
            assert!(!is_unixfs_file_block(bytes), "{bytes:?}");
        }
    }

    #[test]
    fn loopback_hosts() {
        for host in [
            "localhost",
            "LOCALHOST:8000",
            "127.0.0.1",
            "127.8.9.1:80",
            "[::1]:80",
            "[::1]",
        ] {
            assert!(is_loopback_host(host), "{host}");
        }
        for host in [
            "peer.example",
            "localhost.example.com",
            "10.0.0.1",
            "0.0.0.0:80",
            "128.0.0.1",
            "[2606:4700::1111]:443",
            "",
        ] {
            assert!(!is_loopback_host(host), "{host}");
        }
    }

    #[test]
    fn preview_ids_are_accepted_only_from_loopback() {
        let preview = "b64-L3MvbS5nbGIAMTIzLWhvc3Q=";
        // A scene id of an SDK preview: base64 of `path-machineId`, no NUL inside.
        let scene = "b64-L3Byb2plY3RzL3NjZW5lLTEyMzQ1";
        assert!(preview_id_accepted(scene, "localhost:8000"));
        assert!(!preview_id_accepted(scene, "peer.example"));
        assert!(!preview_id_accepted("b64-!!!not base64!!!", "127.0.0.1"));
        assert!(preview_id_accepted(preview, "127.0.0.1:8000"));
        assert!(preview_id_accepted(preview, "localhost:8000"));
        assert!(!preview_id_accepted(preview, "peer.example"));
        assert!(!preview_id_accepted(preview, "10.0.0.5:8000"));
        // Not a preview id, whatever the host.
        assert!(!preview_id_accepted("payload", "127.0.0.1"));
        // The rule is in `ensure_matches`: a canonical CID is verified from loopback too.
        let cid = "bafkreifzjut3te2nhyekklss27nh3k72ysco7y32koao5eei66wof36n5e";
        assert!(ensure_matches(b"tampered", cid, "http://127.0.0.1:1/contents/x").is_err());
        assert!(ensure_matches(b"x", preview, "http://127.0.0.1:1/contents/x").is_ok());
        assert!(ensure_matches(b"x", preview, "https://peer.example/contents/x").is_err());
    }

    #[test]
    fn local_store_bytes_must_match_a_canonical_cid() {
        let cid = "bafkreifzjut3te2nhyekklss27nh3k72ysco7y32koao5eei66wof36n5e";
        assert!(local_bytes_ok(b"hello world", cid));
        assert!(!local_bytes_ok(b"hello world!", cid));
        assert!(local_bytes_ok(b"anything", "b64-L3MvbS5nbGIAMTIzLWhvc3Q="));
        assert!(local_bytes_ok(b"anything", "qmglb"));
    }
}
