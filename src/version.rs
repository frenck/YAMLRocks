//! Detection of a document's `%YAML <major>.<minor>` version directive.
//!
//! Two ways in. [`declared_version`] reads it from the directives the parser
//! hands each document, which is how a load picks each document's schema.
//! [`leading_yaml_version`] is a cheap, allocation-free textual scan of the
//! stream prefix (an optional byte order mark, blank lines, comments, and
//! `%`-directives) for the first document's declaration, for the callers that
//! need it without parsing (`yaml_version()`). It is pure, parses no body, and
//! does no I/O, in the same spirit as [`crate::schema::find_schema_ref`].
//!
//! When present, the directive is authoritative for which schema resolves the
//! document's scalars: a `%YAML 1.1` document reads under the 1.1 schema and a
//! `%YAML 1.2` (or any other `1.x`) document under the 1.2 core schema,
//! regardless of the caller's `OPT_YAML_1_1`/`OPT_UPGRADE_1_1` choice. This is
//! what lets an upgraded, stamped file stop being re-interpreted as 1.1.
//!
//! A directive belongs to the one document that follows it. In a stream, each
//! document reads under its own `%YAML` directive, and a document without one
//! reads under the caller's options (see
//! [`Schema::for_document`](crate::resolver::Schema::for_document)).

/// The `(major, minor)` version from the leading `%YAML` directive of the first
/// document, or `None` when the stream declares none.
pub fn leading_yaml_version(input: &str) -> Option<(u32, u32)> {
    // A leading byte order mark is not part of any line's content.
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    // YAML ends a line at `\n`, `\r\n` or a lone `\r`, so the scan does too,
    // to agree with the parser. A `\r\n` leaves an empty piece between, which
    // reads as a blank line.
    for raw in input.split(['\n', '\r']) {
        let line = raw.trim_start();
        if line.is_empty() {
            // A blank line in the stream prefix; a directive may still follow.
            continue;
        }
        if let Some(rest) = line.strip_prefix('%') {
            // A directive line. Only `%YAML` carries a version; other
            // directives (`%TAG`) are skipped.
            if is_yaml_directive(rest) {
                return directive_version(rest);
            }
            continue;
        }
        if line.starts_with('#') {
            // A comment in the stream prefix; the directive may still follow.
            continue;
        }
        // The first content line, or a `---`/`...` marker, ends the prefix: a
        // `%YAML` directive must appear before it, so there is none.
        break;
    }
    None
}

/// The `(major, minor)` version a document's `%YAML` directive declares, given
/// the document's directives as the parser hands them over (each one's text
/// after its `%`, like `YAML 1.1` or `TAG !e! tag:example.com,2000:`), or
/// `None` when none of them is a `%YAML` directive.
pub fn declared_version<S: AsRef<str>>(directives: &[S]) -> Option<(u32, u32)> {
    directives
        .iter()
        .map(AsRef::as_ref)
        .find(|text| is_yaml_directive(text))
        .and_then(directive_version)
}

/// Whether a directive's text (after its `%`) is a `%YAML` directive.
fn is_yaml_directive(text: &str) -> bool {
    text.split_whitespace().next() == Some("YAML")
}

/// The version a `%YAML` directive's text (after its `%`) names. An in-line
/// comment (` #...`) is not part of it.
fn directive_version(text: &str) -> Option<(u32, u32)> {
    text.split_whitespace()
        .take_while(|part| !part.starts_with('#'))
        .nth(1)
        .and_then(parse_version)
}

/// Whether a declared version selects the YAML 1.1 schema. Only `1.1` does; any
/// other `1.x` (and by extension the absence of a directive, handled by the
/// caller) uses the 1.2 core schema.
pub fn selects_yaml_11(version: (u32, u32)) -> bool {
    version == (1, 1)
}

fn parse_version(text: &str) -> Option<(u32, u32)> {
    let (major, minor) = text.split_once('.')?;
    Some((parse_component(major)?, parse_component(minor)?))
}

fn parse_component(component: &str) -> Option<u32> {
    if component.is_empty() || !component.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    component.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::{declared_version, leading_yaml_version};

    #[test]
    fn detects_declared_versions() {
        assert_eq!(leading_yaml_version("%YAML 1.1\n---\nx: 1\n"), Some((1, 1)));
        assert_eq!(leading_yaml_version("%YAML 1.2\n---\nx: 1\n"), Some((1, 2)));
    }

    #[test]
    fn none_when_absent() {
        assert_eq!(leading_yaml_version("x: 1\n"), None);
        assert_eq!(leading_yaml_version("---\nx: 1\n"), None);
    }

    #[test]
    fn skips_prefix_noise() {
        // A BOM, comments, blank lines, and a %TAG directive precede %YAML.
        let input = "\u{feff}# header\n\n%TAG !e! tag:example,2000:\n%YAML 1.1\n---\nx: 1\n";
        assert_eq!(leading_yaml_version(input), Some((1, 1)));
    }

    #[test]
    fn reads_every_yaml_line_break() {
        // A lone `\r` ends a line as `\n` and `\r\n` do.
        for input in [
            "# head\r%YAML 1.1\r---\rx: 1\r",
            "# head\r\n%YAML 1.1\r\n---\r\nx: 1\r\n",
        ] {
            assert_eq!(leading_yaml_version(input), Some((1, 1)), "{input:?}");
        }
    }

    #[test]
    fn ignores_a_directive_in_the_body() {
        // Once content begins, a later `%YAML` is not a prefix directive.
        assert_eq!(leading_yaml_version("x: 1\n%YAML 1.1\n"), None);
    }

    #[test]
    fn rejects_malformed_version() {
        assert_eq!(leading_yaml_version("%YAML 1\n---\nx: 1\n"), None);
        assert_eq!(leading_yaml_version("%YAML x.y\n---\nx: 1\n"), None);
    }

    #[test]
    fn reads_the_version_from_parsed_directives() {
        assert_eq!(declared_version(&["YAML 1.1"]), Some((1, 1)));
        assert_eq!(declared_version(&["YAML 1.2 # stamped"]), Some((1, 2)));

        // A `%TAG` directive may come first; it carries no version.
        let directives = ["TAG !e! tag:example.com,2000:", "YAML 1.1"];
        assert_eq!(declared_version(&directives), Some((1, 1)));
    }

    #[test]
    fn no_version_without_a_yaml_directive() {
        assert_eq!(declared_version::<&str>(&[]), None);
        assert_eq!(declared_version(&["TAG !e! tag:example.com,2000:"]), None);
    }
}
