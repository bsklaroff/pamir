//! A manifest's or an index's blobs, the labels containerd's garbage
//! collector follows from one blob to the next, and the key of an image's
//! unpacked layers.
//!
//! [`read`] is the one reader of a manifest in Pamir, and [`diff_ids`] the
//! one reader of an image's config. Each refuses a document that containerd
//! 2.4.1 might read another way, and reads every other document as
//! containerd does (containerd's source, `core/images/image.go`, `Children`
//! and `RootFS`). See `docs/reference/internals/image-store.md`.

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt::{self, Display, Formatter},
};

use serde::{
    Deserialize, Deserializer,
    de::{DeserializeOwned, IgnoredAny, MapAccess, Visitor},
};
use serde_json::{Error as JsonError, from_slice, from_str, value::RawValue};

use crate::record::Digest;

/// The media type of an OCI image manifest.
const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";

/// The media type of a Docker manifest of version 2 schema 2.
const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";

/// The media type of an OCI image index.
const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";

/// The media type of a Docker manifest list.
const DOCKER_MANIFEST_LIST: &str = "application/vnd.docker.distribution.manifest.list.v2+json";

/// The start of every label containerd's collector follows to a blob.
const CONTENT_LABEL: &str = "containerd.io/gc.ref.content";

/// The annotation that marks a manifest as another's referrer. containerd
/// labels such a child by its digest, and not by its place.
const SUBJECT_ANNOTATION: &str = "io.containerd.manifest.subject";

/// A manifest or an index, as [`read`] reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub form: Form,
    /// The blobs the document names, in order: an image's config and then
    /// its layers, or an index's manifests.
    pub blobs: Vec<Blob>,
}

/// The form of a document. The media type it came with decides it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// An image manifest names a config and layers.
    Image,
    /// An index names manifests.
    Index,
}

impl Form {
    /// The form of a media type, or `None` for a media type of neither.
    pub fn of(media_type: &str) -> Option<Self> {
        match media_type {
            OCI_MANIFEST | DOCKER_MANIFEST => Some(Self::Image),
            OCI_INDEX | DOCKER_MANIFEST_LIST => Some(Self::Index),
            _ => None,
        }
    }
}

/// A blob that a manifest or an index names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blob {
    pub part: Part,
    pub media_type: String,
    pub digest: Digest,
    pub size: u64,
    pub platform: Option<Platform>,
    pub annotations: BTreeMap<String, String>,
}

/// The part a blob has in the manifest or the index that names it. A number
/// is the blob's place among its kind, from 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Config,
    Layer(usize),
    Manifest(usize),
}

/// The platform a descriptor names, as the descriptor writes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Platform {
    pub os: String,
    pub architecture: String,
    pub variant: String,
    pub os_features: Vec<String>,
}

/// A refusal to read a manifest, an index, or an image's config.
#[derive(Debug)]
pub enum ManifestError {
    /// The document came with this media type. The media type is of
    /// neither form.
    MediaType(String),
    /// The bytes are not JSON, or a field is of the wrong type or out of
    /// range for the reader of JSON.
    Json(JsonError),
    /// A field holds what containerd reads only in another form: a time that
    /// is not a string, or a size above the largest `i64`.
    Unread(&'static str),
    /// The document has `fsLayers`, the layers of a Docker manifest of
    /// schema 1. containerd does not read schema 1.
    SchemaOne,
    /// The document came as one form and holds the other's fields, or names
    /// the other's media type.
    Form(Form),
    /// The object has this field twice. Go's reader reads the second into
    /// the first: objects merge, list elements merge in place, and any
    /// other value is replaced. A `null` clears a list, a map, or an object
    /// held by pointer, and leaves any other value as it was. A field Go
    /// does not know it skips both times, and the reader refuses that too,
    /// so that it checks repeats with no list of the fields Go skips.
    Repeated(String),
    /// The field named first differs from the field named second only by
    /// case. Go's reader takes the first for the second.
    Case(String, &'static str),
    /// The object lacks this field.
    Missing(&'static str),
    /// This field holds `null` where Pamir needs a value.
    Null(&'static str),
    /// The document nests arrays and objects deeper than 128 levels.
    Nesting,
    /// This text names a blob or a layer and is not a SHA-256 or SHA-512
    /// digest.
    Digest(String),
    /// A descriptor's `data` is not base64 with its padding.
    Data,
    /// This text is not an RFC 3339 time.
    Time(String),
}

impl Display for ManifestError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::MediaType(media_type) => write!(
                formatter,
                "the media type {media_type:?} is not a manifest's or an index's media type"
            ),
            Self::Json(error) => write!(formatter, "the JSON does not read: {error}"),
            Self::Unread(what) => write!(formatter, "the document holds {what}"),
            Self::SchemaOne => formatter.write_str("a manifest of schema 1 is not read"),
            Self::Form(Form::Image) => {
                formatter.write_str("a manifest was expected, and an index found")
            }
            Self::Form(Form::Index) => {
                formatter.write_str("an index was expected, and a manifest found")
            }
            Self::Repeated(field) => write!(formatter, "the field {field:?} appears twice"),
            Self::Case(field, known) => write!(
                formatter,
                "the field {field:?} differs from `{known}` only by case"
            ),
            Self::Missing(field) => write!(formatter, "the field `{field}` is missing"),
            Self::Null(field) => write!(formatter, "the field `{field}` is null"),
            Self::Nesting => formatter.write_str("the document nests deeper than 128 levels"),
            Self::Digest(digest) => {
                write!(formatter, "{digest:?} is not a SHA-256 or SHA-512 digest")
            }
            Self::Data => formatter.write_str("a descriptor's data is not padded base64"),
            Self::Time(time) => write!(formatter, "{time:?} is not an RFC 3339 time"),
        }
    }
}

impl Error for ManifestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Json(error) => Some(error),
            Self::Unread(_)
            | Self::MediaType(_)
            | Self::SchemaOne
            | Self::Form(_)
            | Self::Repeated(_)
            | Self::Case(..)
            | Self::Missing(_)
            | Self::Null(_)
            | Self::Nesting
            | Self::Digest(_)
            | Self::Data
            | Self::Time(_) => None,
        }
    }
}

impl From<JsonError> for ManifestError {
    fn from(error: JsonError) -> Self {
        Self::Json(error)
    }
}

/// An object's fields in order, each with its value's text. Reading the
/// fields this way shows a field the object has twice.
struct Fields<'a>(Vec<(String, &'a RawValue)>);

impl<'de: 'a, 'a> Deserialize<'de> for Fields<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FieldsVisitor;

        impl<'de> Visitor<'de> for FieldsVisitor {
            type Value = Fields<'de>;

            fn expecting(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
                formatter.write_str("an object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut fields = Vec::new();
                while let Some(field) = map.next_entry::<String, &'de RawValue>()? {
                    fields.push(field);
                }
                Ok(Fields(fields))
            }
        }

        deserializer.deserialize_map(FieldsVisitor)
    }
}

/// Folds a field's name as Go matches names ignoring case. Only a letter
/// whose other cases include an ASCII letter can match a field's name, so
/// the long s and the Kelvin sign are the only others folded.
fn fold(name: &str) -> impl Iterator<Item = char> + '_ {
    name.chars().map(|character| match character {
        '\u{17f}' => 'S',
        '\u{212a}' => 'K',
        other => other.to_ascii_uppercase(),
    })
}

/// Reads an object whose known fields are `known`, and gives each known
/// field's value, by the field's place among `known`.
///
/// A field the object has twice is refused, and so is one that differs
/// from a known field only by case. Go's reader would merge the first and
/// take the second for the known field. Other fields are skipped, as Go
/// skips them.
fn fields<'a, const COUNT: usize>(
    text: &'a str,
    known: [&'static str; COUNT],
) -> Result<[Option<&'a RawValue>; COUNT], ManifestError> {
    let Fields(object) = from_str(text)?;
    let mut values = [None; COUNT];
    let mut seen = BTreeSet::new();
    for (field, value) in &object {
        if !seen.insert(field.as_str()) {
            return Err(ManifestError::Repeated(field.clone()));
        }
        match known.iter().position(|name| name == field) {
            Some(place) => {
                if let Some(slot) = values.get_mut(place) {
                    *slot = Some(*value);
                }
            }
            None => {
                if let Some(name) = known.iter().find(|name| fold(name).eq(fold(field))) {
                    return Err(ManifestError::Case(field.clone(), name));
                }
            }
        }
    }
    Ok(values)
}

/// The most levels of arrays and objects a document may nest.
///
/// serde_json refuses deeper nesting in a value it reads, and skips a value
/// it does not read without counting its levels. The whole document is
/// therefore checked first, whichever field holds the levels. Go's reader
/// takes up to 10,000 levels, so Pamir refuses some documents containerd
/// reads.
const MOST_NESTING: usize = 128;

/// Refuses a document that nests arrays and objects deeper than
/// [`MOST_NESTING`] anywhere.
fn nesting(bytes: &[u8]) -> Result<(), ManifestError> {
    let mut depth = 0_usize;
    let mut in_string = false;
    let mut escaped = false;
    for byte in bytes {
        if in_string {
            match (escaped, byte) {
                (true, _) => escaped = false,
                (false, b'\\') => escaped = true,
                (false, b'"') => in_string = false,
                (false, _) => {}
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'[' | b'{' => {
                depth += 1;
                if depth > MOST_NESTING {
                    return Err(ManifestError::Nesting);
                }
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    Ok(())
}

/// Reads a field's value as a type, or the type's default where the field
/// is absent or `null`, as Go reads it.
fn value<T: DeserializeOwned + Default>(field: Option<&RawValue>) -> Result<T, ManifestError> {
    match field {
        Some(value) => Ok(from_str::<Option<T>>(value.get())?.unwrap_or_default()),
        None => Ok(T::default()),
    }
}

/// Returns `true` if a field is absent, or holds `null`.
fn null(field: Option<&RawValue>) -> bool {
    field.is_none_or(|value| value.get() == "null")
}

/// The field, where it is there and holds something other than `null`.
fn present(field: Option<&RawValue>) -> Option<&RawValue> {
    field.filter(|_| !null(field))
}

/// Reads a digest.
fn digest(text: String) -> Result<Digest, ManifestError> {
    text.parse().map_err(|_| ManifestError::Digest(text))
}

/// Checks that text is base64 in the standard alphabet with its padding, a
/// part of what Go's `base64.StdEncoding` takes.
fn base64(text: &str) -> bool {
    let bytes = text.as_bytes();
    let body = bytes
        .strip_suffix(b"==")
        .or_else(|| bytes.strip_suffix(b"="))
        .unwrap_or(bytes);
    bytes.len().is_multiple_of(4)
        && body
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'))
}

/// Checks that text is an RFC 3339 time with a two-digit hour and a fraction
/// after a point, a part of what Go's `time.Parse(time.RFC3339, …)` takes.
fn rfc3339(text: &str) -> bool {
    let bytes = text.as_bytes();
    let number = |at: usize, count: usize| -> Option<u32> {
        let digits = bytes.get(at..at + count)?;
        digits.iter().all(u8::is_ascii_digit).then(|| {
            digits
                .iter()
                .fold(0, |total, digit| total * 10 + u32::from(digit - b'0'))
        })
    };
    let separators = [(4, b'-'), (7, b'-'), (10, b'T'), (13, b':'), (16, b':')];
    let (Some(year), Some(month), Some(day), Some(hour), Some(minute), Some(second)) = (
        number(0, 4),
        number(5, 2),
        number(8, 2),
        number(11, 2),
        number(14, 2),
        number(17, 2),
    ) else {
        return false;
    };
    if !separators
        .iter()
        .all(|(at, separator)| bytes.get(*at) == Some(separator))
        || !(1..=12).contains(&month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return false;
    }
    let mut at = 19;
    if bytes.get(at) == Some(&b'.') {
        at += 1;
        let start = at;
        while bytes.get(at).is_some_and(u8::is_ascii_digit) {
            at += 1;
        }
        if at == start {
            return false;
        }
    }
    let zone = match bytes.get(at) {
        Some(b'Z') => at + 1 == bytes.len(),
        Some(b'+' | b'-') => {
            at + 6 == bytes.len()
                && bytes.get(at + 3) == Some(&b':')
                && number(at + 1, 2).is_some_and(|hours| hours <= 23)
                && number(at + 4, 2).is_some_and(|minutes| minutes <= 59)
        }
        Some(_) | None => false,
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    zone && (1..=days).contains(&day)
}

/// Reads a time a config may hold, from the string's bytes with no escape
/// undone. A time written with an escape is therefore refused, though Go
/// undoes the escape and reads it.
fn time(field: Option<&RawValue>) -> Result<(), ManifestError> {
    if null(field) {
        return Ok(());
    }
    let literal = field.map(RawValue::get).unwrap_or_default();
    let Some(time) = literal
        .strip_prefix('"')
        .and_then(|literal| literal.strip_suffix('"'))
    else {
        return Err(ManifestError::Unread("a time that is not a string"));
    };
    if rfc3339(time) {
        Ok(())
    } else {
        Err(ManifestError::Time(time.to_owned()))
    }
}

/// Reads a descriptor: an OCI `ocispec.Descriptor`. The fields Pamir has no
/// use for are read only for their types.
fn descriptor(text: &str) -> Result<Described, ManifestError> {
    let [
        media_type,
        digest_text,
        size,
        urls,
        annotations,
        data,
        platform,
        artifact_type,
    ] = fields(
        text,
        [
            "mediaType",
            "digest",
            "size",
            "urls",
            "annotations",
            "data",
            "platform",
            "artifactType",
        ],
    )?;
    value::<Vec<String>>(urls)?;
    value::<String>(artifact_type)?;
    let data: String = value(data)?;
    if !base64(&data) {
        return Err(ManifestError::Data);
    }
    let size: u64 = value(size)?;
    if i64::try_from(size).is_err() {
        return Err(ManifestError::Unread("a size above 9223372036854775807"));
    }
    let platform = match present(platform) {
        Some(text) => Some(described_platform(text.get())?),
        None => None,
    };
    Ok(Described {
        media_type: value(media_type)?,
        digest: digest(value(digest_text)?)?,
        size,
        platform,
        annotations: value(annotations)?,
    })
}

/// A descriptor as [`descriptor`] reads it, before it is given a part.
struct Described {
    media_type: String,
    digest: Digest,
    size: u64,
    platform: Option<Platform>,
    annotations: BTreeMap<String, String>,
}

impl Described {
    fn blob(self, part: Part) -> Blob {
        Blob {
            part,
            media_type: self.media_type,
            digest: self.digest,
            size: self.size,
            platform: self.platform,
            annotations: self.annotations,
        }
    }
}

/// Reads a descriptor's platform: an OCI `ocispec.Platform`.
fn described_platform(text: &str) -> Result<Platform, ManifestError> {
    let [architecture, os, os_version, os_features, variant] = fields(
        text,
        ["architecture", "os", "os.version", "os.features", "variant"],
    )?;
    value::<String>(os_version)?;
    Ok(Platform {
        os: value(os)?,
        architecture: value(architecture)?,
        variant: value(variant)?,
        os_features: value(os_features)?,
    })
}

/// Reads a list of descriptors, each with the part its place gives it.
fn descriptors(
    field: Option<&RawValue>,
    part: fn(usize) -> Part,
) -> Result<Vec<Blob>, ManifestError> {
    let list: Vec<&RawValue> = match present(field) {
        Some(text) => from_str(text.get())?,
        None => Vec::new(),
    };
    list.iter()
        .enumerate()
        .map(|(place, text)| Ok(descriptor(text.get())?.blob(part(place))))
        .collect()
}

/// Reads a manifest or an index that came with `media_type`: the media type
/// a registry served it with, cut at its first `;` as containerd cuts it, or
/// the one a descriptor named. The caller bounds the length of `bytes`.
///
/// The reader never reads a document another way than containerd does, and
/// refuses one it might. [`ManifestError`] lists what it refuses.
pub fn read(bytes: &[u8], media_type: &str) -> Result<Manifest, ManifestError> {
    let form =
        Form::of(media_type).ok_or_else(|| ManifestError::MediaType(media_type.to_owned()))?;
    nesting(bytes)?;
    let text: &RawValue = from_slice(bytes)?;
    let [
        document_media_type,
        config,
        layers,
        manifests,
        schema_1_layers,
        schema_version,
        artifact_type,
        subject,
        annotations,
    ] = fields(
        text.get(),
        [
            "mediaType",
            "config",
            "layers",
            "manifests",
            "fsLayers",
            "schemaVersion",
            "artifactType",
            "subject",
            "annotations",
        ],
    )?;
    if schema_1_layers.is_some() {
        return Err(ManifestError::SchemaOne);
    }
    let named = Form::of(&value::<String>(document_media_type)?);
    let contradicted = match form {
        Form::Image => manifests.is_some() || named == Some(Form::Index),
        Form::Index => config.is_some() || layers.is_some() || named == Some(Form::Image),
    };
    if contradicted {
        return Err(ManifestError::Form(form));
    }
    value::<i64>(schema_version)?;
    value::<String>(artifact_type)?;
    value::<BTreeMap<String, String>>(annotations)?;
    if let Some(subject) = present(subject) {
        descriptor(subject.get())?;
    }
    let blobs = match form {
        Form::Image => {
            let config = config.ok_or(ManifestError::Missing("config"))?;
            if null(Some(config)) {
                return Err(ManifestError::Null("config"));
            }
            let mut blobs = vec![descriptor(config.get())?.blob(Part::Config)];
            blobs.extend(descriptors(layers, Part::Layer)?);
            blobs
        }
        Form::Index => descriptors(manifests, Part::Manifest)?,
    };
    Ok(Manifest { form, blobs })
}

/// Returns `true` if a media type is an image config's media type, as
/// containerd's unpacker takes one (containerd's source,
/// `core/images/mediatypes.go`, `IsConfigType`).
pub fn is_config_type(media_type: &str) -> bool {
    matches!(
        media_type,
        "application/vnd.docker.container.image.v1+json"
            | "application/vnd.oci.image.config.v1+json"
    )
}

/// Returns `true` if a media type is a layer's media type (containerd's source,
/// `core/images/mediatypes.go`, `IsLayerType`). A Docker layer's media type is
/// compared without its suffixes.
pub fn is_layer_type(media_type: &str) -> bool {
    let base = media_type
        .split_once('+')
        .map_or(media_type, |(base, _)| base);
    media_type.starts_with("application/vnd.oci.image.layer.")
        || matches!(
            base,
            "application/vnd.docker.image.rootfs.diff.tar"
                | "application/vnd.docker.image.rootfs.diff.tar.gzip"
                | "application/vnd.docker.image.rootfs.foreign.diff.tar"
                | "application/vnd.docker.image.rootfs.foreign.diff.tar.gzip"
                | "application/vnd.docker.image.rootfs.diff.tar.zstd"
                | "application/vnd.erofs.layer.v1"
        )
}

/// The label containerd's collector follows from a blob, named for the
/// blob's media type (containerd's source, `core/images/mediatypes.go`,
/// `ChildGCLabels`). A label that ends in `.` takes a number after it.
/// containerd's two checkpoint configs count as configs here.
fn child_label(blob: &Blob) -> String {
    if blob.annotations.contains_key(SUBJECT_ANNOTATION) {
        return format!("{CONTENT_LABEL}.referrer.sha256.");
    }
    let media_type = blob.media_type.as_str();
    let checkpoint = matches!(
        media_type,
        "application/vnd.containerd.container.criu.checkpoint.criu.tar"
            | "application/vnd.containerd.container.checkpoint.config.v1+proto"
    );
    if is_config_type(media_type) || checkpoint {
        format!("{CONTENT_LABEL}.config")
    } else if matches!(media_type, OCI_MANIFEST | DOCKER_MANIFEST) {
        format!("{CONTENT_LABEL}.m.")
    } else if is_layer_type(media_type) {
        format!("{CONTENT_LABEL}.l.")
    } else {
        format!("{CONTENT_LABEL}.")
    }
}

/// The labels that keep a manifest's or an index's blobs from containerd's
/// collector, to be written on the manifest's or the index's own blob.
///
/// The labels are the ones containerd's client writes when it pulls, so a
/// record with these labels and a record containerd pulled are kept the same
/// way (containerd's source, `core/images/handlers.go`,
/// `SetChildrenMappedLabels`). A label is named for its blob's media type.
/// The second and later blobs under one name take a number after it, and so
/// does each blob under a name that ends in `.`. A referrer's label is named
/// for the first twelve digits of its digest's hash, whatever its
/// algorithm.
pub fn collector_labels(blobs: &[Blob]) -> BTreeMap<String, String> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut labels = BTreeMap::new();
    for blob in blobs {
        let name = child_label(blob);
        let count = counts.entry(name.clone()).or_default();
        let place = *count;
        *count += 1;
        let label = if name.ends_with(".sha256.") {
            let hash = blob.digest.hexadecimal().get(..12).unwrap_or_default();
            format!("{name}{hash}")
        } else if place > 0 || name.ends_with('.') {
            format!("{name}{place}")
        } else {
            name
        };
        labels.insert(label, blob.digest.to_string());
    }
    labels
}

/// Reads the digest of each layer's uncompressed bytes, `rootfs.diff_ids`,
/// from an image's config, an OCI `ocispec.Image`.
///
/// The reader refuses a config containerd might read another way, as
/// [`read`] does, and checks each field containerd reads for its type. A
/// time is refused unless it is RFC 3339 with a two-digit hour, a part of
/// what Go takes. The caller bounds the length of `config`.
pub fn diff_ids(config: &[u8]) -> Result<Vec<Digest>, ManifestError> {
    nesting(config)?;
    let text: &RawValue = from_slice(config)?;
    let [
        rootfs,
        created,
        author,
        settings,
        history,
        architecture,
        os,
        os_version,
        os_features,
        variant,
    ] = fields(
        text.get(),
        [
            "rootfs",
            "created",
            "author",
            "config",
            "history",
            "architecture",
            "os",
            "os.version",
            "os.features",
            "variant",
        ],
    )?;
    time(created)?;
    for field in [author, architecture, os, os_version, variant] {
        value::<String>(field)?;
    }
    value::<Vec<String>>(os_features)?;
    if let Some(settings) = present(settings) {
        image_settings(settings.get())?;
    }
    if let Some(history) = present(history) {
        let steps: Vec<&RawValue> = from_str(history.get())?;
        for step in steps {
            let [created, created_by, author, comment, empty_layer] = fields(
                step.get(),
                ["created", "created_by", "author", "comment", "empty_layer"],
            )?;
            time(created)?;
            for field in [created_by, author, comment] {
                value::<String>(field)?;
            }
            value::<bool>(empty_layer)?;
        }
    }
    let Some(rootfs) = present(rootfs) else {
        return Ok(Vec::new());
    };
    let [kind, diff_ids] = fields(rootfs.get(), ["type", "diff_ids"])?;
    value::<String>(kind)?;
    value::<Vec<String>>(diff_ids)?
        .into_iter()
        .map(digest)
        .collect()
}

/// Reads a config's settings, an OCI `ocispec.ImageConfig`, for their types.
fn image_settings(text: &str) -> Result<(), ManifestError> {
    let [
        user,
        exposed_ports,
        environment,
        entrypoint,
        command,
        volumes,
        working_directory,
        labels,
        stop_signal,
        arguments_escaped,
    ] = fields(
        text,
        [
            "User",
            "ExposedPorts",
            "Env",
            "Entrypoint",
            "Cmd",
            "Volumes",
            "WorkingDir",
            "Labels",
            "StopSignal",
            "ArgsEscaped",
        ],
    )?;
    for field in [user, working_directory, stop_signal] {
        value::<String>(field)?;
    }
    for field in [environment, entrypoint, command] {
        value::<Vec<String>>(field)?;
    }
    for field in [exposed_ports, volumes] {
        value::<BTreeMap<String, BTreeMap<String, IgnoredAny>>>(field)?;
    }
    value::<BTreeMap<String, String>>(labels)?;
    value::<bool>(arguments_escaped)?;
    Ok(())
}

/// The key of each layer's committed snapshot, in the layers' order
/// (`github.com/opencontainers/image-spec/identity`, `ChainIDs`).
///
/// The first layer's key is its diff id. Each later key is the SHA-256 of
/// the key before it, a space, and the layer's diff id. containerd and
/// BuildKit name an unpacked layer's snapshot the same way, so Pamir finds a
/// layer either of them unpacked.
pub fn chain_keys(diff_ids: &[Digest]) -> Vec<Digest> {
    let mut keys: Vec<Digest> = Vec::with_capacity(diff_ids.len());
    for diff_id in diff_ids {
        let key = match keys.last() {
            Some(previous) => Digest::of(format!("{previous} {diff_id}").as_bytes()),
            None => diff_id.clone(),
        };
        keys.push(key);
    }
    keys
}

/// The label that keeps a snapshot from containerd's collector. On an
/// image's config, with the top layer's chain key as its value, the label
/// keeps the unpacked image for as long as the config stays.
pub fn snapshot_label(snapshotter: &str) -> String {
    format!("containerd.io/gc.ref.snapshot.{snapshotter}")
}
