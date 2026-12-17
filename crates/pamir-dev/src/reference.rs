//! Writes a reference page of the documentation from the comments in a
//! schema: the API's, and the internal ones of pamird's records and of the
//! worker API.

use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
};

use prost_reflect::{
    DescriptorPool, EnumDescriptor, FieldDescriptor, FileDescriptor, Kind, MessageDescriptor,
    ServiceDescriptor,
};

/// A page of reference, and the schema it is written from.
pub(crate) struct Page<'a> {
    /// The page's title.
    pub(crate) title: &'a str,
    /// The paragraph under the title, if the page has one.
    pub(crate) introduction: Option<&'a str>,
    /// The root of the schema. Every `.proto` file under it is rendered.
    pub(crate) root: PathBuf,
    /// The other schema that the files import, if they import one.
    pub(crate) imports: Option<Imports<'a>>,
}

/// A schema that a page's own schema imports, which another page renders.
pub(crate) struct Imports<'a> {
    /// The root of the schema.
    pub(crate) root: PathBuf,
    /// The page that renders it, as a link from this one.
    pub(crate) page: &'a str,
}

/// Renders `page` from every `.proto` file under its root.
pub(crate) fn generate(page: &Page<'_>) -> Result<String, Box<dyn Error>> {
    let mut files = Vec::new();
    find_schema_files(&page.root, &page.root, &mut files)?;
    files.sort();
    let mut roots = vec![&page.root];
    roots.extend(page.imports.as_ref().map(|imports| &imports.root));
    let descriptors = protox::compile(&files, roots)?;
    let pool = DescriptorPool::from_file_descriptor_set(descriptors)?;
    let rendered = render(&pool, &files, page.title, page.introduction);
    Ok(match &page.imports {
        Some(imports) => link_elsewhere(&rendered, imports.page),
        None => rendered,
    })
}

/// Sends each link of a page to a type that it has no section for to `other`,
/// the page that has one.
fn link_elsewhere(rendered: &str, other: &str) -> String {
    let mut parts = rendered.split("](#");
    let mut page = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let name = part.split(')').next().unwrap_or_default();
        let here = rendered.contains(&format!("<a id=\"{name}\">"));
        page.push_str("](");
        page.push_str(if here { "" } else { other });
        page.push('#');
        page.push_str(part);
    }
    page
}

/// Collects the `.proto` files under `directory`, as paths from `proto_root`.
fn find_schema_files(
    proto_root: &Path,
    directory: &Path,
    files: &mut Vec<PathBuf>,
) -> Result<(), Box<dyn Error>> {
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        if path.is_dir() {
            find_schema_files(proto_root, &path, files)?;
        } else if path
            .extension()
            .is_some_and(|extension| extension == "proto")
        {
            files.push(path.strip_prefix(proto_root)?.to_path_buf());
        }
    }
    Ok(())
}

/// Renders the page titled `title` for `files`, leaving out the files they
/// import. A package's files are rendered together, whatever order they
/// compile in, so that each package is one section.
fn render(
    pool: &DescriptorPool,
    files: &[PathBuf],
    title: &str,
    introduction: Option<&str>,
) -> String {
    let mut page = format!("<!-- This file is generated. DO NOT EDIT -->\n\n# {title}\n");
    if let Some(introduction) = introduction {
        push_paragraph(&mut page, introduction);
    }
    let mut rendered: Vec<FileDescriptor> = pool
        .files()
        .filter(|file| {
            files
                .iter()
                .any(|path| path.as_path() == Path::new(file.name()))
        })
        .collect();
    rendered.sort_by(|a, b| (a.package_name(), a.name()).cmp(&(b.package_name(), b.name())));
    let mut package = None;
    for file in rendered {
        if package.as_deref() != Some(file.package_name()) {
            page.push_str(&format!("\n## {}\n", file.package_name()));
            package = Some(file.package_name().to_owned());
        }
        for service in file.services() {
            render_service(&mut page, &service);
        }
        for message in file.messages() {
            render_message(&mut page, &message);
        }
        for enumeration in file.enums() {
            render_enum(&mut page, &enumeration);
        }
    }
    page
}

/// Renders a service, with a section for each of its calls.
fn render_service(page: &mut String, service: &ServiceDescriptor) {
    let file = service.parent_file();
    push_heading(page, "###", service.name(), service.full_name());
    push_paragraph(page, &comment(&file, service.path()));
    for method in service.methods() {
        push_heading(page, "####", method.name(), method.full_name());
        push_paragraph(page, &comment(&file, method.path()));
        let stream = |streaming| if streaming { "a stream of " } else { "" };
        page.push_str(&format!(
            "\n- Request: {}{}\n- Response: {}{}\n",
            stream(method.is_client_streaming()),
            message_link(&method.input(), &file),
            stream(method.is_server_streaming()),
            message_link(&method.output(), &file),
        ));
    }
}

/// Renders a message and the messages and enums declared inside it. What a
/// oneof's own comment says follows the table of its fields.
fn render_message(page: &mut String, message: &MessageDescriptor) {
    let file = message.parent_file();
    push_heading(
        page,
        "###",
        name_in_package(message.full_name(), &file),
        message.full_name(),
    );
    push_paragraph(page, &comment(&file, message.path()));
    if message.fields().len() > 0 {
        page.push_str("\n| Field | Type | Description |\n|---|---|---|\n");
    }
    for field in message.fields() {
        let mut description = table_cell(&comment(&file, field.path()));
        if let Some(oneof) = field
            .containing_oneof()
            .filter(|oneof| !oneof.is_synthetic())
        {
            description = format!("One of `{}`. {description}", oneof.name());
        }
        page.push_str(&format!(
            "| `{}` | {} | {} |\n",
            field.name(),
            field_type(&field),
            description.trim_end(),
        ));
    }
    for oneof in message.oneofs().filter(|oneof| !oneof.is_synthetic()) {
        let text = comment(&file, oneof.path());
        if !text.is_empty() {
            push_paragraph(page, &format!("`{}`: {text}", oneof.name()));
        }
    }
    for child in message
        .child_messages()
        .filter(|child| !child.is_map_entry())
    {
        render_message(page, &child);
    }
    for child in message.child_enums() {
        render_enum(page, &child);
    }
}

/// Renders an enum, with a row for each of its values.
fn render_enum(page: &mut String, enumeration: &EnumDescriptor) {
    let file = enumeration.parent_file();
    push_heading(
        page,
        "###",
        name_in_package(enumeration.full_name(), &file),
        enumeration.full_name(),
    );
    push_paragraph(page, &comment(&file, enumeration.path()));
    page.push_str("\n| Name | Number | Description |\n|---|---|---|\n");
    for value in enumeration.values() {
        page.push_str(&format!(
            "| `{}` | {} | {} |\n",
            value.name(),
            value.number(),
            table_cell(&comment(&file, value.path())),
        ));
    }
}

/// The comment written above whatever the schema declares at `path`, as
/// Markdown.
fn comment(file: &FileDescriptor, path: &[i32]) -> String {
    let Some(source) = &file.file_descriptor_proto().source_code_info else {
        return String::new();
    };
    source
        .location
        .iter()
        .find(|location| location.path == path)
        .map(|location| {
            let text = location
                .leading_comments()
                .lines()
                .map(|line| line.strip_prefix(' ').unwrap_or(line))
                .collect::<Vec<_>>()
                .join("\n");
            escape_tags(text.trim())
        })
        .unwrap_or_default()
}

/// Writes each `<` of `text` so that it reads as itself. Left as it is, a
/// name between angle brackets is a tag of HTML, which a page shows nothing
/// of. Code between backticks is kept as written, since it is shown so.
fn escape_tags(text: &str) -> String {
    let mut escaped = String::new();
    // The length of the run of backticks that opened the code `rest` is in.
    let mut code = None;
    let mut rest = text;
    while let Some(character) = rest.chars().next() {
        let length = if character == '`' {
            let run = rest.len() - rest.trim_start_matches('`').len();
            code = match code {
                None => Some(run),
                Some(open) if open == run => None,
                Some(open) => Some(open),
            };
            run
        } else {
            character.len_utf8()
        };
        if character == '<' && code.is_none() {
            escaped.push_str("&lt;");
        } else {
            escaped.push_str(&rest[..length]);
        }
        rest = &rest[length..];
    }
    escaped
}

/// Appends a heading for what the schema names `full_name`, under an anchor
/// of that name, which no other heading has. The anchor the site makes from
/// a heading's text is shared by every heading that reads the same.
fn push_heading(page: &mut String, level: &str, text: &str, full_name: &str) {
    page.push_str(&format!("\n<a id=\"{full_name}\"></a>\n\n{level} {text}\n"));
}

/// Appends `text` as a paragraph of its own, if there is any.
fn push_paragraph(page: &mut String, text: &str) {
    if !text.is_empty() {
        page.push_str(&format!("\n{text}\n"));
    }
}

/// Fits `text` in one cell of a table.
fn table_cell(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('|', "\\|")
}

/// How a field's type reads in the schema, linked where it is on the page.
fn field_type(field: &FieldDescriptor) -> String {
    let file = field.parent_file();
    if let Kind::Message(entry) = field.kind()
        && field.is_map()
    {
        return format!(
            "map&lt;{}, {}&gt;",
            kind_name(&entry.map_entry_key_field().kind(), &file),
            kind_name(&entry.map_entry_value_field().kind(), &file),
        );
    }
    let kind = kind_name(&field.kind(), &file);
    if field.is_list() {
        format!("repeated {kind}")
    } else if field.field_descriptor_proto().proto3_optional() {
        format!("optional {kind}")
    } else {
        kind
    }
}

/// The schema's name for a type, as `from` names it, linked where it is on
/// the page.
fn kind_name(kind: &Kind, from: &FileDescriptor) -> String {
    let scalar = match kind {
        Kind::Message(message) => return message_link(message, from),
        Kind::Enum(enumeration) => {
            return link(enumeration.full_name(), &enumeration.parent_file(), from);
        }
        Kind::Double => "double",
        Kind::Float => "float",
        Kind::Int32 => "int32",
        Kind::Int64 => "int64",
        Kind::Uint32 => "uint32",
        Kind::Uint64 => "uint64",
        Kind::Sint32 => "sint32",
        Kind::Sint64 => "sint64",
        Kind::Fixed32 => "fixed32",
        Kind::Fixed64 => "fixed64",
        Kind::Sfixed32 => "sfixed32",
        Kind::Sfixed64 => "sfixed64",
        Kind::Bool => "bool",
        Kind::String => "string",
        Kind::Bytes => "bytes",
    };
    format!("`{scalar}`")
}

/// A link to a message's section, as `from` names the message.
fn message_link(message: &MessageDescriptor, from: &FileDescriptor) -> String {
    link(message.full_name(), &message.parent_file(), from)
}

/// A link to the section of a type that `file` declares, named as `from`
/// names it: in full unless both are of one package. A type of another
/// project, which the page has no section for, is named in full and not
/// linked.
fn link(full_name: &str, file: &FileDescriptor, from: &FileDescriptor) -> String {
    if file.package_name().starts_with("google.") {
        return format!("`{full_name}`");
    }
    let name = if file.package_name() == from.package_name() {
        name_in_package(full_name, file)
    } else {
        full_name
    };
    format!("[`{name}`](#{full_name})")
}

/// A type's name without the package `file` declares it in.
fn name_in_package<'a>(full_name: &'a str, file: &FileDescriptor) -> &'a str {
    full_name
        .strip_prefix(file.package_name())
        .and_then(|name| name.strip_prefix('.'))
        .unwrap_or(full_name)
}

#[cfg(test)]
mod tests {
    use std::{error::Error, path::PathBuf};

    use insta::assert_snapshot;
    use prost_reflect::DescriptorPool;

    use super::{link_elsewhere, render};

    /// A schema with one of everything renders each as the page shows it.
    /// Every heading has an anchor of its own, though a call, a message, and
    /// a message inside another read alike, and two packages name a message
    /// the same. Each package is one section, though another's file compiles
    /// between two of its own.
    #[test]
    fn renders_every_kind_of_declaration() -> Result<(), Box<dyn Error>> {
        let files = ["more.proto", "node.proto", "reference.proto"].map(PathBuf::from);
        let descriptors =
            protox::compile(&files, [concat!(env!("CARGO_MANIFEST_DIR"), "/testdata")])?;
        let pool = DescriptorPool::from_file_descriptor_set(descriptors)?;
        assert_snapshot!(render(&pool, &files, "API", None), @r#"
        <!-- This file is generated. DO NOT EDIT -->

        # API

        ## example.node.v1

        <a id="example.node.v1.Job"></a>

        ### Job

        A job, as a node holds it.

        | Field | Type | Description |
        |---|---|---|
        | `started` | [`example.v1.Job`](#example.v1.Job) | The job it was started as. |

        ## example.v1

        <a id="example.v1.StartRequestLabel"></a>

        ### StartRequestLabel

        Reads as the label inside StartRequest does, and as the call Logs does.

        | Field | Type | Description |
        |---|---|---|
        | `job` | [`example.node.v1.Job`](#example.node.v1.Job) | A node's record of a job, whose type shares its name with a message here. |
        | `logs` | [`Logs`](#example.v1.Logs) | What it printed. |

        <a id="example.v1.Logs"></a>

        ### Logs

        What a job printed.

        | Field | Type | Description |
        |---|---|---|
        | `lines` | repeated [`LogLine`](#example.v1.LogLine) | Each line. |

        <a id="example.v1.JobService"></a>

        ### JobService

        Runs jobs.

        A second paragraph about the service.

        <a id="example.v1.JobService.Start"></a>

        #### Start

        Starts a job.

        - Request: [`StartRequest`](#example.v1.StartRequest)
        - Response: [`Job`](#example.v1.Job)

        <a id="example.v1.JobService.Logs"></a>

        #### Logs

        Follows what a job prints.

        - Request: [`LogsRequest`](#example.v1.LogsRequest)
        - Response: a stream of [`LogLine`](#example.v1.LogLine)

        <a id="example.v1.JobService.Attach"></a>

        #### Attach

        Talks to a job as it runs.

        - Request: a stream of [`LogLine`](#example.v1.LogLine)
        - Response: a stream of [`LogLine`](#example.v1.LogLine)

        <a id="example.v1.StartRequest"></a>

        ### StartRequest

        What Start is sent.

        | Field | Type | Description |
        |---|---|---|
        | `argv` | repeated `string` | The command, \| and its arguments. |
        | `environment` | map&lt;`string`, `string`&gt; | The job's environment. |
        | `not_before` | `google.protobuf.Timestamp` | When it may start, at the earliest. |
        | `node` | `string` | One of `placement`. The node to run on. |
        | `label` | [`StartRequest.Label`](#example.v1.StartRequest.Label) | One of `placement`. A label a node must carry. |

        `placement`: Where the job runs.

        <a id="example.v1.StartRequest.Label"></a>

        ### StartRequest.Label

        A name and its value.

        | Field | Type | Description |
        |---|---|---|
        | `name` | `string` |  |

        <a id="example.v1.Job"></a>

        ### Job

        A job.

        | Field | Type | Description |
        |---|---|---|
        | `phase` | [`Phase`](#example.v1.Phase) | How far along it is. |
        | `label` | [`StartRequest.Label`](#example.v1.StartRequest.Label) | Where it was asked to run. |

        <a id="example.v1.LogsRequest"></a>

        ### LogsRequest

        <a id="example.v1.LogLine"></a>

        ### LogLine

        A line a job printed, kept under `logs/<job>` as &lt;job>/&lt;stream>.

        | Field | Type | Description |
        |---|---|---|
        | `line` | `bytes` |  |
        | `number` | optional `uint64` | The line's number, where the job counts its lines. |

        <a id="example.v1.Phase"></a>

        ### Phase

        How far along a job is.

        | Name | Number | Description |
        |---|---|---|
        | `PHASE_UNSPECIFIED` | 0 | Not said. |
        | `PHASE_RUNNING` | 1 |  |
        "#);
        Ok(())
    }

    /// A page of one file of a schema links to its own types on the page, and
    /// to every other on the page that renders them, whichever package each is
    /// in.
    #[test]
    fn links_to_types_on_another_page() -> Result<(), Box<dyn Error>> {
        let files = ["more.proto"].map(PathBuf::from);
        let descriptors =
            protox::compile(&files, [concat!(env!("CARGO_MANIFEST_DIR"), "/testdata")])?;
        let pool = DescriptorPool::from_file_descriptor_set(descriptors)?;
        let page = render(&pool, &files, "More", None);
        assert_snapshot!(link_elsewhere(&page, "other.md"), @r#"
        <!-- This file is generated. DO NOT EDIT -->

        # More

        ## example.v1

        <a id="example.v1.StartRequestLabel"></a>

        ### StartRequestLabel

        Reads as the label inside StartRequest does, and as the call Logs does.

        | Field | Type | Description |
        |---|---|---|
        | `job` | [`example.node.v1.Job`](other.md#example.node.v1.Job) | A node's record of a job, whose type shares its name with a message here. |
        | `logs` | [`Logs`](#example.v1.Logs) | What it printed. |

        <a id="example.v1.Logs"></a>

        ### Logs

        What a job printed.

        | Field | Type | Description |
        |---|---|---|
        | `lines` | repeated [`LogLine`](other.md#example.v1.LogLine) | Each line. |
        "#);
        Ok(())
    }
}
