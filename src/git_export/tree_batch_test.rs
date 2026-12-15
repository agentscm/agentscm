use super::*;

const OID_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OID_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const OID_C: &str = "cccccccccccccccccccccccccccccccccccccccc";

fn record(oid: &str, kind: &str, body: &[u8]) -> Vec<u8> {
    let mut out = format!("{oid} {kind} {}\n", body.len()).into_bytes();
    out.extend_from_slice(body);
    out.push(b'\n');
    out
}

#[test]
fn parse_batch_handles_arbitrary_order_duplicates_missing_and_oversized() {
    let mut stdout = Vec::new();
    stdout.extend_from_slice(&record(OID_B, "blob", b"second\nline"));
    stdout.extend_from_slice(format!("{OID_C} missing\n").as_bytes());
    stdout.extend_from_slice(&record(OID_A, "blob", b"first"));
    stdout.extend_from_slice(&record(OID_B, "blob", b"second\nline"));
    stdout.extend_from_slice(&record(OID_A, "blob", b"0123456789abcdef"));

    let parsed =
        parse_cat_file_batch_blobs(&stdout, &[OID_B, OID_C, OID_A, OID_B, OID_A], 12).unwrap();
    assert_eq!(
        parsed,
        vec![
            BatchBlob::Found(b"second\nline".to_vec()),
            BatchBlob::Missing,
            BatchBlob::Found(b"first".to_vec()),
            BatchBlob::Found(b"second\nline".to_vec()),
            BatchBlob::Oversized(16),
        ]
    );
}

#[test]
fn parse_batch_rejects_interrupted_malformed_wrong_oid_non_blob_and_trailing_output() {
    // Interrupted / truncated payload.
    let truncated = format!("{OID_A} blob 10\nshort\n");
    assert!(matches!(
        parse_cat_file_batch_blobs(truncated.as_bytes(), &[OID_A], 1024),
        Err(Error::Invalid(_))
    ));

    // Missing trailing newline after payload.
    let no_lf = format!("{OID_A} blob 3\nabc");
    assert!(matches!(
        parse_cat_file_batch_blobs(no_lf.as_bytes(), &[OID_A], 1024),
        Err(Error::Invalid(_))
    ));

    // Wrong OID in header.
    let wrong_oid = record(OID_B, "blob", b"hi");
    assert!(matches!(
        parse_cat_file_batch_blobs(&wrong_oid, &[OID_A], 1024),
        Err(Error::Invalid(_))
    ));

    // Non-blob object type.
    let tree_obj = record(OID_A, "tree", b"hi");
    assert!(matches!(
        parse_cat_file_batch_blobs(&tree_obj, &[OID_A], 1024),
        Err(Error::Invalid(_))
    ));

    // Malformed header (missing size).
    let malformed = format!("{OID_A} blob\n");
    assert!(matches!(
        parse_cat_file_batch_blobs(malformed.as_bytes(), &[OID_A], 1024),
        Err(Error::Invalid(_))
    ));

    // Size yielding `end == usize::MAX` must not overflow `end + 1`.
    let prefix = format!("{OID_A} blob ");
    // Find the exact size where `start + size == usize::MAX`.
    let max_size_str = (usize::MAX - (prefix.len() + 20 + 1)).to_string();
    let exact_size = usize::MAX - (prefix.len() + max_size_str.len() + 1);
    let boundary = format!("{prefix}{exact_size}\n");
    assert!(matches!(
        parse_cat_file_batch_blobs(boundary.as_bytes(), &[OID_A], 1024),
        Err(Error::Invalid(_))
    ));

    // Unexpected extra trailing bytes.
    let mut extra = record(OID_A, "blob", b"ok");
    extra.extend_from_slice(b"junk\n");
    assert!(matches!(
        parse_cat_file_batch_blobs(&extra, &[OID_A], 1024),
        Err(Error::Invalid(_))
    ));
}

#[cfg(unix)]
#[test]
fn read_batch_blobs_reads_duplicates_reversed_order_and_detects_missing() {
    let git_path = std::path::PathBuf::from(
        std::env::var("AGENTSCM_TEST_GIT").unwrap_or_else(|_| "/usr/bin/git".into()),
    );
    let temp = tempfile::tempdir().unwrap();
    let bare = temp.path().join("bare.git");
    std::fs::create_dir(&bare).unwrap();
    let status = std::process::Command::new(&git_path)
        .args(["init", "--bare", "--quiet", "--object-format=sha1"])
        .arg(&bare)
        .status()
        .unwrap();
    assert!(status.success());

    let git = Git::new(&git_path, bare).unwrap();
    let oid_a = git.write_object("blob", b"alpha\n").unwrap();
    let oid_b = git.write_object("blob", b"beta\0binary").unwrap();

    // Arbitrary order + duplicate OIDs.
    let mut blobs = Vec::new();
    visit_batch_blobs(
        &git,
        &[
            (oid_b.as_str(), 11),
            (oid_a.as_str(), 6),
            (oid_b.as_str(), 11),
        ],
        |_, bytes| {
            blobs.push(bytes);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(
        blobs,
        vec![
            b"beta\0binary".to_vec(),
            b"alpha\n".to_vec(),
            b"beta\0binary".to_vec(),
        ]
    );

    // Missing object returns MissingObject.
    let missing = "0".repeat(40);
    assert!(matches!(
        visit_batch_blobs(&git, &[(missing.as_str(), 0)], |_, _| Ok(())),
        Err(Error::MissingObject(_))
    ));
}
