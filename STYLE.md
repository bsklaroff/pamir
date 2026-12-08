# Style guide

## Comments

1. Say why the code is the way it is, not what the next line plainly does.
1. Keep comments to a few sentences. A longer rationale belongs in `docs/reference/internals/`,
   cited by path.
1. Write plain English a newcomer can follow. Avoid jargon and coined shorthand.
1. Describe the code as it is. Do not narrate a change, e.g., "now", "no longer", or "previously".
1. Prefer a block comment at the top of a file (`//!`) or before an item (`///`) over comments in
   function bodies.
1. Every `unsafe` block has a `// SAFETY:` comment saying why it is sound.
1. When changing code, fix or delete the comments that describe it.

## Documentation

1. Use periods at the end of all sentences, including lists unless they enumerate single items.
1. Use a serial (Oxford) comma before the conjunction that ends a list of three or more, in
   documentation, comments, and messages alike, e.g., "a version, a kind, and a length".
1. Use American spellings in documentation, comments, messages, and names.
1. Avoid language that patronizes the reader, e.g., "simply do this".
1. Only refer to "the user" in internal or contributor documentation.
1. Avoid "we" in favor of "Pamir" or imperative language.
1. Describe how Pamir works today, in the present tense. Do not document what does not exist yet.
1. Do not describe history, e.g., "superseded", "earlier scheme", or "was dropped".
1. Do not keep plans or proposals in the repository.
1. Markdown files should be wrapped at 100 characters.

### Sections

The documentation is divided into:

1. Guides
2. Concepts
3. Reference documentation

#### Guides

1. Should assume no previous knowledge about Pamir.
1. May assume basic knowledge of the domain.
1. Should refer to relevant concept documentation.
1. Should have a clear flow.
1. Should be followed by a clear call to action.
1. Should cover the basic behavior needed to get started.
1. Should not cover behavior in detail.
1. Should not enumerate all possibilities.
1. Should avoid linking to reference documentation unless not covered in a concept document.
1. Should be written from second-person point of view.
1. Should use the imperative voice.

#### Concepts

1. Should cover behavior in detail.
1. Should not enumerate all possibilities.
1. Should cover most common configuration.
1. Should refer to the relevant reference documentation.
1. Should be written from the third-person point of view, not second-person (i.e., avoid "you").
1. Should not use the imperative voice.

#### Reference documentation

1. Should enumerate all options.
1. Should generally be generated from documentation in the code.
1. Should be written from the third-person point of view, not second-person (i.e., avoid "you").
1. Should not use the imperative voice.
1. Internals pages are for whoever changes Pamir. They should say how a subsystem works, and why.

### Code blocks

1. All code blocks should have a language marker.
1. When using `console` syntax, use `$` to indicate commands — everything else is output.
1. Never use the `bash` syntax when displaying command output.
1. Command output should rarely be included — it's hard to keep up-to-date.
