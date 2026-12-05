use std::{error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_image_store::record::{Digest, RecordName, Repository, Tag, digest_filter, push_tag};

/// The record names a push, a builder, and a pull write, each read back.
const NAMES: [&str; 8] = [
    "app:1",
    "project-1/app:v1.2",
    "docker.io/library/busybox:latest",
    "docker.io/envoyproxy/envoy@sha256:4f5e5d1b3a9c0e7f6a8b2c1d0e9f8a7b6c5d4e3f2a1b0c9d8e7f6a5b4c3d2e1f",
    "a__b/c--d/e_f:_tag",
    "a/b:V1.2-rc_3",
    "0:0",
    "a@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
];

/// A record's name is a repository and a tag or a repository and a digest.
/// A name of neither form is in no repository: a host with a port, a
/// capital, or a tag and a digest both.
#[test]
fn a_record_name_is_a_repository_and_a_tag_or_a_digest() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    for text in NAMES {
        writeln!(outcomes, "{text:?}: {:?}", text.parse::<RecordName>())?;
    }
    for text in [
        "localhost:5000/x:1",
        "Project/app:1",
        "a/b:1@sha256:4f5e5d1b3a9c0e7f6a8b2c1d0e9f8a7b6c5d4e3f2a1b0c9d8e7f6a5b4c3d2e1f",
        "a//b:1",
        "a/b",
        "",
        "/a:1",
        "a/:1",
        "a___b:1",
        "a._b:1",
        "a..b:1",
        "a.-b:1",
        "a_:1",
        "a.:1",
        "a-:1",
        "a:-1",
        "a:.1",
        "a:1:2",
        "a@sha256:E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855",
        "a@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b85",
        "a@sha512:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        "a@sha512:cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e",
        "a@sha384:38b060a751ac96384cd9327eb1b1e36a21fdb71114be07434c0cc7bf63f6e1da274edebfe76f65fbd51ad2f14898b95b",
        "a@e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
    ] {
        writeln!(outcomes, "{text:?}: {:?}", text.parse::<RecordName>())?;
    }
    let part = "p".repeat(127);
    let longest = format!("{part}/{part}");
    writeln!(
        outcomes,
        "a repository of 255: {}",
        longest.parse::<Repository>().is_ok()
    )?;
    writeln!(
        outcomes,
        "a repository of 256: {:?}",
        format!("{longest}p").parse::<Repository>()
    )?;
    writeln!(
        outcomes,
        "a tag of 128: {}",
        "t".repeat(128).parse::<Tag>().is_ok()
    )?;
    writeln!(
        outcomes,
        "a tag of 129: {:?}",
        "t".repeat(129).parse::<Tag>()
    )?;
    assert_snapshot!(outcomes, @r#"
    "app:1": Ok(Tagged { repository: Repository("app"), tag: Tag("1") })
    "project-1/app:v1.2": Ok(Tagged { repository: Repository("project-1/app"), tag: Tag("v1.2") })
    "docker.io/library/busybox:latest": Ok(Tagged { repository: Repository("docker.io/library/busybox"), tag: Tag("latest") })
    "docker.io/envoyproxy/envoy@sha256:4f5e5d1b3a9c0e7f6a8b2c1d0e9f8a7b6c5d4e3f2a1b0c9d8e7f6a5b4c3d2e1f": Ok(Digested { repository: Repository("docker.io/envoyproxy/envoy"), digest: Digest("sha256:4f5e5d1b3a9c0e7f6a8b2c1d0e9f8a7b6c5d4e3f2a1b0c9d8e7f6a5b4c3d2e1f") })
    "a__b/c--d/e_f:_tag": Ok(Tagged { repository: Repository("a__b/c--d/e_f"), tag: Tag("_tag") })
    "a/b:V1.2-rc_3": Ok(Tagged { repository: Repository("a/b"), tag: Tag("V1.2-rc_3") })
    "0:0": Ok(Tagged { repository: Repository("0"), tag: Tag("0") })
    "a@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855": Ok(Digested { repository: Repository("a"), digest: Digest("sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855") })
    "localhost:5000/x:1": Err(RecordNameError)
    "Project/app:1": Err(RecordNameError)
    "a/b:1@sha256:4f5e5d1b3a9c0e7f6a8b2c1d0e9f8a7b6c5d4e3f2a1b0c9d8e7f6a5b4c3d2e1f": Err(RecordNameError)
    "a//b:1": Err(RecordNameError)
    "a/b": Err(RecordNameError)
    "": Err(RecordNameError)
    "/a:1": Err(RecordNameError)
    "a/:1": Err(RecordNameError)
    "a___b:1": Err(RecordNameError)
    "a._b:1": Err(RecordNameError)
    "a..b:1": Err(RecordNameError)
    "a.-b:1": Err(RecordNameError)
    "a_:1": Err(RecordNameError)
    "a.:1": Err(RecordNameError)
    "a-:1": Err(RecordNameError)
    "a:-1": Err(RecordNameError)
    "a:.1": Err(RecordNameError)
    "a:1:2": Err(RecordNameError)
    "a@sha256:E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855": Err(RecordNameError)
    "a@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b85": Err(RecordNameError)
    "a@sha512:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855": Err(RecordNameError)
    "a@sha512:cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e": Ok(Digested { repository: Repository("a"), digest: Digest("sha512:cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e") })
    "a@sha384:38b060a751ac96384cd9327eb1b1e36a21fdb71114be07434c0cc7bf63f6e1da274edebfe76f65fbd51ad2f14898b95b": Err(RecordNameError)
    "a@e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855": Err(RecordNameError)
    a repository of 255: true
    a repository of 256: Err(RepositoryError)
    a tag of 128: true
    a tag of 129: Err(TagError)
    "#);
    Ok(())
}

/// Writing a record's name and reading it undo each other, so pamird and the
/// registry find each other's records.
#[test]
fn writing_and_reading_a_record_name_undo_each_other() -> Result<(), Box<dyn Error>> {
    for text in NAMES {
        let name: RecordName = text.parse()?;
        assert_eq!(name.to_string(), text);
        assert_eq!(name.to_string().parse::<RecordName>()?, name);
    }
    let repository: Repository = "project-1/app".parse()?;
    let tagged = RecordName::Tagged {
        repository: repository.clone(),
        tag: "v1.2".parse()?,
    };
    let digested = RecordName::Digested {
        repository,
        digest: Digest::of(b""),
    };
    assert_snapshot!(format!("{tagged}\n{digested}"), @"
    project-1/app:v1.2
    project-1/app@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
    ");
    Ok(())
}

/// `Digest::of` gives the SHA-256 digest. The filter is the text
/// containerd's listing takes to find the records of one manifest.
#[test]
fn a_digest_finds_its_records() {
    let digest = Digest::of(b"");
    assert_eq!(
        digest.as_str(),
        "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_snapshot!(digest_filter(&digest), @r#"target.digest=="sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855""#);
}

/// A tag never moves: a push of a tag that names another manifest is
/// refused, and a push of the manifest it names writes nothing.
#[test]
fn a_tag_never_moves() -> Result<(), Box<dyn Error>> {
    let pushed = Digest::of(b"pushed");
    let other = Digest::of(b"other");
    let mut outcomes = String::new();
    writeln!(outcomes, "no record: {:?}", push_tag(None, &pushed))?;
    writeln!(
        outcomes,
        "the same manifest: {:?}",
        push_tag(Some(&pushed), &pushed)
    )?;
    writeln!(
        outcomes,
        "another manifest: {:?}",
        push_tag(Some(&other), &pushed)
    )?;
    assert_snapshot!(outcomes, @"
    no record: Make
    the same manifest: Unchanged
    another manifest: Refuse
    ");
    Ok(())
}
