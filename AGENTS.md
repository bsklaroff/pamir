- Read CONTRIBUTING.md for guidelines on how to run tools
- Read STYLE.md for guidelines on how to write comments and documentation

## General

- PREFER deleting code over adding it. Remove dead paths, one-caller wrappers, options nothing sets,
  and compatibility for states nothing produces
- PREFER a refactor that simplifies the task at hand over building on top of a complication
- NEVER perform builds with the release profile, unless asked or reproducing performance issues
- NEVER assume clippy warnings or test failures are pre-existing, it is very rare that `main` has
  warnings
- DO NOT leak our conversation, prompt, or iteration history into code comments, pull request
  descriptions, or other maintainer-facing prose. Write for readers who have not seen our
  conversation
- PREFER one plain statement per sentence in comments and documentation, and name the thing being
  described in the first words
- AVOID opening with a `What …` or `Why …` clause, hanging the point off a trailing `, which …`
  clause, or ending a clause on a preposition, e.g., write "The egress proxy that receives a pod's
  dialed connections" over "A pod's egress proxy, which its dialed connections are for"
- AVOID elliptical possessives, where the noun after `'s` is left for the reader to supply, e.g.,
  write "no deadline, since it lasts as long as the blob" over "no deadline, since its length is the
  blob's"

## Tests

- PREFER integration tests, e.g., at `it/...` over unit tests. Use unit tests for code that has no
  outside to drive it from, e.g., a parser
- PREFER real sockets, pipes, temporary directories, and in-memory SQLite over stand-ins, wherever a
  test can have them without root
- ALWAYS fake another program, e.g., containerd or pamird, by serving its protocol inside the test's
  process, from the service its schema generates
- PREFER keeping what code decides apart from the calls that carry it out, and testing the decisions
  as plain functions
- DO NOT write unit tests for code that needs root or a namespace of its own
- PREFER a few rich tests over many narrow ones
- PREFER tests and test helpers that return `Result` and use `?` over `.unwrap()`, which clippy
  refuses outside a `#[test]` function
- ALWAYS ensure that new tests use the same style as existing tests for all parts of the test
- ALWAYS check whether the behavior of a new test is already covered by an existing test
- DO NOT repeat tests for every flag alias, boolean spelling, or unrelated option combination.
  Include a variant only when it exercises behavior specific to the change; shared parsing and
  rendering belong in tests for their owning layer
- PREFER explicit fixture setup and arguments over local helpers that hide the inputs just to reduce
  repetition
- PREFER putting tests in the relevant existing test module. Keep fixtures focused on the behavior
  under test. Explain a non-obvious regression scenario in a test doc comment
- PREFER `insta` snapshots following patterns in nearby tests over substring assertions
- PREFER `assert_cmd_snapshot!` for a program's output over manual output parsing, sorting, or
  reconstructed snapshots
- DO NOT run integration test scenarios in loops or share their snapshots with
  `insta::allow_duplicates!`. Write explicit command invocations and snapshots; use separate named
  tests for independent scenarios
- NEVER use real timers, the wall clock, or the real network in unit tests. Wait on a condition or
  fake the clock instead of sleeping. A socket pair or a unix socket in a temporary directory is not
  the network
- NEVER assert on elapsed time. Bound a slow path with the test's timeout instead
- PREFER testing a cap by lowering it for the test over making as many things as production allows
- NEVER write an assertion on random output that can be satisfied by chance
- ALWAYS explain in a test doc comment why a test takes over two seconds
- PREFER running specific tests over running the entire test suite
- NEVER pipe a test run through `tail` or `head`, the failure details print before the summary

## Rust

- AVOID using `panic!`, `unreachable!`, `.unwrap()`, and clippy rule ignores
- AVOID `unsafe` code wherever safe code can do the same
- PREFER patterns like `if let` to handle fallibility
- PREFER exhaustive `match` expressions without wildcard (`_`) arms over `matches!`, so new enum
  variants require explicit handling
- PREFER `#[expect()]` with a `reason` over `#[allow()]` if clippy must be disabled
- PREFER let chains (`if let` combined with `&&`) over nested `if let` statements
- PREFER top-level imports over local imports or fully qualified names
- AVOID shortening variable names, e.g., use `version` instead of `ver`, and `namespace` instead of
  `ns`
- PREFER [`TypeName`] references when writing Rust doc comments

## Dependencies

- ALWAYS declare a dependency's version once, in `[workspace.dependencies]` of the root
  `Cargo.toml`, and add it with `cargo add`
- NEVER update all dependencies in the lockfile and ALWAYS use `cargo update --precise` to make
  lockfile changes
- NEVER take a dependency version published less than a week ago. Cargo refuses one
  (`.cargo/config.toml`), and DO NOT set `CARGO_RESOLVER_INCOMPATIBLE_PUBLISH_AGE` to get past it
  unless asked

## Commits

- NEVER add "Co-Authored-By" lines, or any other AI attribution, to commit messages, pull request
  descriptions, or code comments
- ALWAYS limit git commit message lines to 80 characters
