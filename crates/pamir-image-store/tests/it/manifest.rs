use std::{error::Error, fmt::Write, fs, path::Path, str::from_utf8};

use insta::assert_snapshot;
use pamir_image_store::{
    manifest::{Manifest, chain_keys, collector_labels, diff_ids, read, snapshot_label},
    record::Digest,
};
use serde_json::{Map, Value, from_str, json};

/// The directory of the documents the cases name.
fn documents() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/it/manifests"))
}

/// A case's document: its text, its bytes in hexadecimal, or a file.
fn document(case: &Value) -> Result<Vec<u8>, Box<dyn Error>> {
    if let Some(text) = case["text"].as_str() {
        return Ok(text.as_bytes().to_vec());
    }
    if let Some(hex) = case["hex"].as_str() {
        let digits = hex.as_bytes();
        return digits
            .chunks(2)
            .map(|pair| Ok(u8::from_str_radix(from_utf8(pair)?, 16)?))
            .collect();
    }
    let file = case["file"].as_str().ok_or("the case has no document")?;
    Ok(fs::read(documents().join(file))?)
}

/// Pamir's answer for a manifest or an index, shaped as the cases record
/// containerd's answer.
fn manifest_answer(manifest: &Manifest) -> Value {
    let blobs: Vec<Value> = manifest
        .blobs
        .iter()
        .map(|blob| {
            let mut answer = Map::new();
            answer.insert("mediaType".to_owned(), json!(blob.media_type));
            answer.insert("digest".to_owned(), json!(blob.digest.as_str()));
            answer.insert("size".to_owned(), json!(blob.size));
            if let Some(platform) = &blob.platform {
                let mut read = Map::new();
                read.insert("os".to_owned(), json!(platform.os));
                read.insert("architecture".to_owned(), json!(platform.architecture));
                if !platform.variant.is_empty() {
                    read.insert("variant".to_owned(), json!(platform.variant));
                }
                if !platform.os_features.is_empty() {
                    read.insert("osFeatures".to_owned(), json!(platform.os_features));
                }
                answer.insert("platform".to_owned(), Value::Object(read));
            }
            if !blob.annotations.is_empty() {
                answer.insert("annotations".to_owned(), json!(blob.annotations));
            }
            Value::Object(answer)
        })
        .collect();
    let labels = collector_labels(&manifest.blobs);
    if labels.is_empty() {
        json!({"blobs": blobs})
    } else {
        json!({"blobs": blobs, "labels": labels})
    }
}

/// Pamir never reads a document another way than containerd 2.4.1 does.
///
/// Each case in `manifests/containerd.json` holds a document and the answer
/// containerd's own code gives for it. `just containerd-answers` records the
/// answers. A manifest's answer is the blobs containerd reads and the labels
/// its client writes for them, and a config's answer is its diff ids. Pamir
/// refuses a case, or gives containerd's answer. Go writes a refusal's text,
/// and the text is not compared.
///
/// Pamir refuses some documents containerd reads, where Go's reader is
/// looser than a strict one: a field twice, a field in another case, bytes
/// that are not UTF-8. The snapshot lists them. A case marked `accept` is a
/// document as tools write it, and Pamir has to read it.
///
/// The test runs every case under one snapshot of refusals, since the cases
/// are data that `just containerd-answers` records from containerd's code,
/// and not scenarios of their own. The answers do not hold a blob's part,
/// and [`each_blob_is_read_with_its_part`] shows those.
#[test]
fn a_document_reads_as_containerd_reads_it_or_is_refused() -> Result<(), Box<dyn Error>> {
    let cases: Vec<Value> = from_str(include_str!("manifests/containerd.json"))?;
    let mut differences = String::new();
    let mut refused = String::new();
    for case in &cases {
        let bytes = document(case)?;
        let pamir = match case["mediaType"].as_str() {
            Some(media_type) => read(&bytes, media_type).map(|manifest| manifest_answer(&manifest)),
            None => diff_ids(&bytes).map(|diff_ids| {
                let diff_ids: Vec<&str> = diff_ids.iter().map(Digest::as_str).collect();
                json!({"diffIds": diff_ids})
            }),
        };
        let containerd = &case["answer"];
        let name = &case["name"];
        match pamir {
            Ok(answer) if answer == *containerd => {}
            Ok(answer) => writeln!(
                differences,
                "{name}:\n  containerd: {containerd}\n  pamir:      {answer}"
            )?,
            Err(error) if case["accept"] == true => {
                writeln!(differences, "{name}: refused, and tools write it: {error}")?;
            }
            Err(_) if containerd.get("refused").is_some() => {}
            Err(error) => writeln!(refused, "{name}: {error}")?,
        }
    }
    assert_eq!(differences, "");
    assert_snapshot!(refused, @r#"
    "a manifest whose config is null": the field `config` is null
    "layers and Layers in one manifest": the field "Layers" differs from `layers` only by case
    "a manifest nested 129 levels deep": the document nests deeper than 128 levels
    "an empty object as a manifest": the field `config` is missing
    "null as a manifest": the JSON does not read: invalid type: null, expected an object at line 1 column 4
    "null as an index": the JSON does not read: invalid type: null, expected an object at line 1 column 4
    "a manifest with no config": the field `config` is missing
    "LAYERS in capitals": the field "LAYERS" differs from `layers` only by case
    "size with a long s": the field "ſize" differs from `size` only by case
    "Layers before layers": the field "Layers" differs from `layers` only by case
    "a repeated config is merged": the field "config" appears twice
    "a repeated mediaType, the last null": the field "mediaType" appears twice
    "a shorter layers then a longer one": the field "layers" appears twice
    "layers then an empty layers": the field "layers" appears twice
    "layers then null": the field "layers" appears twice
    "a repeated platform is merged": the field "platform" appears twice
    "a platform then null": the field "platform" appears twice
    "repeated annotations are merged": the field "annotations" appears twice
    "annotations then null": the field "annotations" appears twice
    "an annotation that is null": the JSON does not read: invalid type: null, expected a string at line 1 column 9
    "a negative size": the JSON does not read: invalid value: integer `-7`, expected u64 at line 1 column 2
    "a size of minus zero": the JSON does not read: invalid type: floating point `-0.0`, expected u64 at line 1 column 2
    "a digest that is no digest": "not a digest" is not a SHA-256 or SHA-512 digest
    "data in base64 across lines": a descriptor's data is not padded base64
    "data as bytes": the JSON does not read: invalid type: sequence, expected a string at line 1 column 0
    "a layer that is null": the JSON does not read: invalid type: null, expected an object at line 1 column 4
    "a surrogate alone": the JSON does not read: unexpected end of hex escape at line 1 column 8
    "a surrogate then a letter": the JSON does not read: lone leading surrogate in hex escape at line 1 column 13
    "a low surrogate first": the JSON does not read: lone leading surrogate in hex escape at line 1 column 7
    "bytes that are not UTF-8 in a digest": the JSON does not read: invalid unicode code point at line 1 column 29
    "bytes that are not UTF-8 in a key": the JSON does not read: invalid unicode code point at line 1 column 164
    "a UTF-8 surrogate in a string": the JSON does not read: invalid unicode code point at line 1 column 25
    "an overlong encoding in a string": the JSON does not read: invalid unicode code point at line 1 column 25
    "a referrer whose digest is short": "sha256:abc" is not a SHA-256 or SHA-512 digest
    "a referrer whose digest has no algorithm": "abcdefabcdefabcdef" is not a SHA-256 or SHA-512 digest
    "a config nested 129 levels deep": the document nests deeper than 128 levels
    "diff ids in another case": the field "Diff_IDs" differs from `diff_ids` only by case
    "diff ids with a long s": the field "diff_idſ" differs from `diff_ids` only by case
    "repeated diff ids": the field "diff_ids" appears twice
    "a diff id that is no digest": "layer one" is not a SHA-256 or SHA-512 digest
    "null as a config": the JSON does not read: invalid type: null, expected an object at line 1 column 4
    "a creation time with a comma": "2006-01-02T15:04:05,5Z" is not an RFC 3339 time
    "a creation time with an hour of one digit": "2006-01-02T1:04:05Z" is not an RFC 3339 time
    "a creation time with an offset of 24 hours": "2006-01-02T15:04:05+24:00" is not an RFC 3339 time
    "a creation time with an offset of 60 minutes": "2006-01-02T15:04:05+01:60" is not an RFC 3339 time
    "a creation time with an escape": "\\u0032006-01-02T15:04:05Z" is not an RFC 3339 time
    "a manifest naming a SHA-384 layer": "sha384:45cebe2b2a497aa2a749d3b76210d0d6c58a3653d555c87fd31d564982c570923330901b0f4a79821fbfeaa507b34239" is not a SHA-256 or SHA-512 digest
    "a manifest whose subject has a SHA-384 digest": "sha384:6a98de7177ffb3d0fca315a20ca7eed695b0a594ad542181cc616e47c0f14158d593a76eaf331f1bf7f8a2cc8b1401bb" is not a SHA-256 or SHA-512 digest
    "an index with its manifests in capitals": the field "MANIFESTS" differs from `manifests` only by case
    "a config with its rootfs in another case": the field "RootFS" differs from `rootfs` only by case
    "a config with a working directory spelled with the Kelvin sign": the field "WorKingDir" differs from `WorkingDir` only by case
    "a layer's urls holding null": the JSON does not read: invalid type: null, expected a string at line 1 column 5
    "a config's Env holding null": the JSON does not read: invalid type: null, expected a string at line 1 column 5
    "a config's history holding null": the JSON does not read: invalid type: null, expected an object at line 1 column 4
    "a config's exposed port that is null": the JSON does not read: invalid type: null, expected a map at line 1 column 14
    "a subject with no digest": "" is not a SHA-256 or SHA-512 digest
    "a schemaVersion of minus zero": the JSON does not read: invalid type: floating point `-0.0`, expected i64 at line 1 column 2
    "an unknown field twice": the field "x" appears twice
    "a diff id that is null": the JSON does not read: invalid type: null, expected a string at line 1 column 5
    "#);
    Ok(())
}

/// A refusal says why. A media type of neither form is refused before the
/// document is read, and so is one with a space before its parameters, as
/// containerd cuts a media type at its first `;` and trims no space.
#[test]
fn a_refusal_says_why() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    for (name, file, media_type) in [
        ("bytes", "oci-manifest.json", "application/octet-stream"),
        (
            "a space before the parameters",
            "oci-manifest.json",
            "application/vnd.oci.image.manifest.v1+json ;charset=utf-8",
        ),
        (
            "schema 1",
            "schema-1.json",
            "application/vnd.oci.image.manifest.v1+json",
        ),
        (
            "both forms",
            "both-forms.json",
            "application/vnd.oci.image.manifest.v1+json",
        ),
        (
            "a size above i64",
            "size-over-int64.json",
            "application/vnd.oci.image.manifest.v1+json",
        ),
    ] {
        let refused = read(&fs::read(documents().join(file))?, media_type).err();
        writeln!(
            outcomes,
            "{name}: {}",
            refused.map(|error| error.to_string()).unwrap_or_default()
        )?;
    }
    assert_snapshot!(outcomes, @r#"
    bytes: the media type "application/octet-stream" is not a manifest's or an index's media type
    a space before the parameters: the media type "application/vnd.oci.image.manifest.v1+json ;charset=utf-8" is not a manifest's or an index's media type
    schema 1: a manifest of schema 1 is not read
    both forms: a manifest was expected, and an index found
    a size above i64: the document holds a size above 9223372036854775807
    "#);
    Ok(())
}

/// Each blob is read with its part: the config, a layer, or an index's
/// manifest, each of the last two with its place counted from 0.
#[test]
fn each_blob_is_read_with_its_part() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    for (name, file, media_type) in [
        (
            "manifest",
            "oci-manifest.json",
            "application/vnd.oci.image.manifest.v1+json",
        ),
        (
            "index",
            "oci-index.json",
            "application/vnd.oci.image.index.v1+json",
        ),
    ] {
        let parts: Vec<String> = read(&fs::read(documents().join(file))?, media_type)?
            .blobs
            .iter()
            .map(|blob| format!("{:?}", blob.part))
            .collect();
        writeln!(outcomes, "{name}: {}", parts.join(", "))?;
    }
    assert_snapshot!(outcomes, @"
    manifest: Config, Layer(0), Layer(1)
    index: Manifest(0), Manifest(1)
    ");
    Ok(())
}

/// A layer's snapshot is keyed by its chain: the first layer's key is its
/// diff id, and each later key is the SHA-256 of the key before it, a space,
/// and the layer's diff id. containerd and BuildKit compute the same keys.
#[test]
fn a_chain_key_names_a_layer_over_those_below_it() -> Result<(), Box<dyn Error>> {
    let layers = diff_ids(include_bytes!("manifests/image-config.json"))?;
    let keys = chain_keys(&layers);
    let mut outcomes = String::new();
    for key in &keys {
        writeln!(outcomes, "{key}")?;
    }
    writeln!(outcomes, "no layers: {:?}", chain_keys(&[]))?;
    writeln!(outcomes, "{}", snapshot_label("overlayfs"))?;
    assert_snapshot!(outcomes, @"
    sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
    sha256:ccd722928bd92476ba1745586fed6e45a102504185ad88cd89e01ff116fd146c
    no layers: []
    containerd.io/gc.ref.snapshot.overlayfs
    ");
    Ok(())
}
