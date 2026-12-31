//! Resolution of the `!env_var` tag (`OPT_ENV_VAR`).
//!
//! `!env_var NAME [default words]` reads an environment variable, falling back
//! to the default text when the variable is unset and erroring on a bare,
//! undefined variable. This is a configuration convention shared by tools such
//! as Home Assistant and ESPHome, not specific to any one of them; the behavior
//! matches home-assistant-libs/annotatedyaml, the de facto reference.

use crate::display::shown;
use crate::roundtrip::ast::{IncludeSource, YamlNode, YamlNodeKind};
use crate::scanner::ScalarStyle;

use super::{
    directive_comments, directive_tag, scalar_text, target_style, IncludeError, IncludeErrorKind,
    IncludeResolver, Inclusion,
};

impl IncludeResolver {
    /// Resolve `!env_var NAME [default words]`: returns the environment
    /// variable, or the default when more than one word is given, or errors
    /// when a bare variable is undefined.
    pub(super) fn resolve_env_var(
        &mut self,
        node: &YamlNode,
        stack: &[Inclusion],
    ) -> Result<YamlNode, IncludeError> {
        let text = scalar_text(node).unwrap_or_default();
        let args: Vec<&str> = text.split_whitespace().collect();
        let value = if args.len() > 1 {
            std::env::var(args[0]).unwrap_or_else(|_| args[1..].join(" "))
        } else if let Some(name) = args.first() {
            match std::env::var(name) {
                Ok(value) => value,
                // A bare, undefined variable is a hard error by default. When the
                // caller opted in, collect the miss and resolve to null instead,
                // so every undefined variable is reported in one pass. A variable
                // given a default never reaches here (it used the default above).
                Err(_) if self.collect_missing_env_vars => {
                    self.missing_env_vars.push(super::MissingReference {
                        name: (*name).to_owned(),
                        file: self.source_file(node.span),
                        span: node.span,
                    });
                    // The null stands for the directive, which a rebuild of
                    // the file writes again: the variable can be set on the
                    // next load.
                    let mut missing = YamlNode::new(YamlNodeKind::Null, node.span);
                    missing.take_position_of(node);
                    missing.set_source(Some(Box::new(IncludeSource {
                        copy_id: 0,
                        tag: directive_tag(node, "!env_var"),
                        target: text.clone().into_boxed_str(),
                        target_style: target_style(node),
                        target_file_id: None,
                        included: None,
                        comments: directive_comments(node),
                    })));
                    return Ok(missing);
                }
                Err(_) => {
                    let message = format!("environment variable {} is not defined", shown(name));
                    return Err(self.error_at(
                        IncludeErrorKind::EnvVarUndefined,
                        message,
                        node.span,
                        stack,
                    ));
                }
            }
        } else {
            String::new()
        };

        // Environment variables are always strings; a quoted style keeps the
        // resolver from coercing e.g. "8080" to an int.
        let mut resolved = YamlNode::new(
            YamlNodeKind::Scalar(value, ScalarStyle::SingleQuoted),
            node.span,
        );
        resolved.take_position_of(node);
        resolved.set_source(Some(Box::new(IncludeSource {
            copy_id: 0,
            tag: directive_tag(node, "!env_var"),
            target: text.into_boxed_str(),
            target_style: target_style(node),
            target_file_id: None,
            included: None,
            comments: directive_comments(node),
        })));
        Ok(resolved)
    }
}
