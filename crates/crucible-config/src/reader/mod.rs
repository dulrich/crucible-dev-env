//! A typed view of one KDL node: positional arguments, properties and children, with every
//! failure reported as a located [`ConfigError`].

use std::ops::RangeInclusive;

use kdl::{KdlDocument, KdlEntry, KdlNode, KdlValue};

use crate::error::{ConfigError, Location};
use crate::model::{Named, Rgb};
use crate::theme::Alpha;

mod size;

/// Converts a char offset into a 1-based line/column.
pub(crate) fn locate(text: &str, offset: usize) -> Location {
    let (mut line, mut column) = (1, 1);
    for ch in text.chars().take(offset) {
        if ch == '\n' {
            line += 1;
            column = 1;
        } else {
            column += 1;
        }
    }
    Location { line, column }
}

/// One node of the parsed document together with the source text its locations refer to.
#[derive(Clone, Copy)]
pub(crate) struct NodeReader<'a> {
    text: &'a str,
    node: &'a KdlNode,
}

impl<'a> NodeReader<'a> {
    pub(crate) fn new(text: &'a str, node: &'a KdlNode) -> Self {
        Self { text, node }
    }

    pub(crate) fn name(&self) -> &'a str {
        self.node.name().value()
    }

    /// Where the node starts.
    pub(crate) fn at(&self) -> Location {
        locate(self.text, self.node.span().offset())
    }

    fn node_name(&self) -> String {
        self.name().to_string()
    }

    // ---- error constructors -------------------------------------------------------------

    /// `UnknownNode` for this node inside `context`.
    pub(crate) fn unknown_node(&self, context: &'static str) -> ConfigError {
        ConfigError::UnknownNode {
            at: self.at(),
            name: self.node_name(),
            context,
        }
    }

    /// `MissingArgument` at the node.
    pub(crate) fn missing(&self, expected: &'static str) -> ConfigError {
        ConfigError::MissingArgument {
            at: self.at(),
            node: self.node_name(),
            expected,
        }
    }

    /// `WrongType` at the node.
    pub(crate) fn wrong_type(&self, what: &str, expected: &'static str) -> ConfigError {
        self.wrong_type_at(self.at(), what, expected)
    }

    fn wrong_type_at(&self, at: Location, what: &str, expected: &'static str) -> ConfigError {
        ConfigError::WrongType {
            at,
            node: self.node_name(),
            what: what.to_string(),
            expected,
        }
    }

    /// `InvalidValue` at the node.
    pub(crate) fn invalid(&self, what: &str, message: String) -> ConfigError {
        self.invalid_at(self.at(), what, message)
    }

    pub(crate) fn invalid_at(&self, at: Location, what: &str, message: String) -> ConfigError {
        ConfigError::InvalidValue {
            at,
            node: self.node_name(),
            what: what.to_string(),
            message,
        }
    }

    fn unexpected_at(&self, at: Location) -> ConfigError {
        ConfigError::UnexpectedArgument {
            at,
            node: self.node_name(),
        }
    }

    // ---- arguments ----------------------------------------------------------------------

    /// The node's positional arguments with their locations.
    pub(crate) fn args(&self) -> Vec<(&'a KdlValue, Location)> {
        self.node
            .entries()
            .iter()
            .filter(|e| e.name().is_none())
            .map(|e| (e.value(), locate(self.text, e.span().offset())))
            .collect()
    }

    /// Rejects any positional argument (for nodes that take none).
    pub(crate) fn no_args(&self) -> Result<(), ConfigError> {
        match self.args().first() {
            Some((_, at)) => Err(self.unexpected_at(*at)),
            None => Ok(()),
        }
    }

    /// Exactly one positional argument, as its entry (value, type annotation and location).
    fn single_arg(&self, expected: &'static str) -> Result<&'a KdlEntry, ConfigError> {
        let mut all = self.node.entries().iter().filter(|e| e.name().is_none());
        let first = all.next().ok_or_else(|| self.missing(expected))?;
        if let Some(e) = all.next() {
            return Err(self.unexpected_at(locate(self.text, e.span().offset())));
        }
        Ok(first)
    }

    /// Exactly one argument, a `#true` / `#false`.
    pub(crate) fn bool_arg(&self) -> Result<bool, ConfigError> {
        self.single_arg("a #true or #false")?
            .value()
            .as_bool()
            .ok_or_else(|| self.wrong_type("argument", "#true or #false"))
    }

    /// Exactly one argument, an integer.
    pub(crate) fn int_arg(&self) -> Result<i128, ConfigError> {
        self.single_arg("an integer")?
            .value()
            .as_integer()
            .ok_or_else(|| self.wrong_type("argument", "an integer"))
    }

    /// Exactly two integer arguments, each within `range`; a wrong count, a non-integer or an
    /// outside value is an error at the offending argument (the integer quoted as written).
    pub(crate) fn int_pair_in(
        &self,
        range: RangeInclusive<i32>,
        labels: [&'static str; 2],
    ) -> Result<(i32, i32), ConfigError> {
        let all = self.args();
        if all.len() < 2 {
            return Err(self.missing(labels[all.len()]));
        }
        if let Some((_, at)) = all.get(2) {
            return Err(self.unexpected_at(*at));
        }
        let mut out = [0_i32; 2];
        for (i, (value, at)) in all.iter().enumerate() {
            let n = value.as_integer().ok_or_else(|| {
                self.wrong_type_at(*at, &format!("argument {}", i + 1), "an integer")
            })?;
            out[i] = i32::try_from(n)
                .ok()
                .filter(|n| range.contains(n))
                .ok_or_else(|| {
                    self.invalid_at(
                        *at,
                        &format!("argument {}", i + 1),
                        format!("{n} is outside {}..={}", range.start(), range.end()),
                    )
                })?;
        }
        Ok((out[0], out[1]))
    }

    /// Exactly one integer argument within `range`; outside it is an `InvalidValue` at the node
    /// that quotes the integer as written (`-1 is outside 8..=64`).
    pub(crate) fn u32_arg_in(&self, range: RangeInclusive<u32>) -> Result<u32, ConfigError> {
        let n = self.int_arg()?;
        u32::try_from(n)
            .ok()
            .filter(|n| range.contains(n))
            .ok_or_else(|| {
                self.invalid(
                    "argument",
                    format!("{n} is outside {}..={}", range.start(), range.end()),
                )
            })
    }

    /// Exactly one string argument naming a [`Named`] value; anything else is an `InvalidValue`
    /// at the node listing the names in table order.
    pub(crate) fn enum_arg<T: Named>(&self, label: &'static str) -> Result<T, ConfigError> {
        self.enum_arg_as(label, "argument")
    }

    /// [`NodeReader::enum_arg`] whose `InvalidValue` names the value `what` (`destination`).
    pub(crate) fn enum_arg_as<T: Named>(
        &self,
        label: &'static str,
        what: &str,
    ) -> Result<T, ConfigError> {
        let s = self.string_arg(label)?;
        T::from_name(s).ok_or_else(|| {
            let list: Vec<&str> = T::NAMES.iter().map(|(_, name)| *name).collect();
            self.invalid(what, format!("`{s}` is not one of {}", list.join(", ")))
        })
    }

    /// Exactly one argument, a number: a KDL float (`1.4167`) or an integer (`2`, widened).
    pub(crate) fn float_arg(&self) -> Result<f64, ConfigError> {
        let value = self.single_arg("a number")?.value();
        #[allow(clippy::cast_precision_loss)]
        value
            .as_float()
            .or_else(|| value.as_integer().map(|n| n as f64))
            .ok_or_else(|| self.wrong_type("argument", "a number"))
    }

    /// Exactly `labels.len()` string arguments, `labels` naming each for a missing-argument error.
    pub(crate) fn string_args(&self, labels: &[&'static str]) -> Result<Vec<&'a str>, ConfigError> {
        let all = self.args();
        let mut out = Vec::new();
        for (i, label) in labels.iter().enumerate() {
            let Some((value, at)) = all.get(i) else {
                return Err(self.missing(label));
            };
            let s = value.as_string().ok_or_else(|| {
                self.wrong_type_at(*at, &format!("argument {}", i + 1), "a string")
            })?;
            out.push(s);
        }
        if let Some((_, at)) = all.get(labels.len()) {
            return Err(self.unexpected_at(*at));
        }
        Ok(out)
    }

    /// Exactly one string argument.
    pub(crate) fn string_arg(&self, label: &'static str) -> Result<&'a str, ConfigError> {
        Ok(self.string_args(&[label])?[0])
    }

    /// The first positional argument as a string, ignoring any further arguments (the caller
    /// re-reads them once the first one decides how many there are).
    pub(crate) fn string_args_min(&self, label: &'static str) -> Result<&'a str, ConfigError> {
        let all = self.args();
        let (value, at) = all.first().ok_or_else(|| self.missing(label))?;
        value
            .as_string()
            .ok_or_else(|| self.wrong_type_at(*at, "argument 1", "a string"))
    }

    /// Exactly one string argument that is not blank; `what` names it in the error.
    pub(crate) fn nonempty_string_arg(
        &self,
        label: &'static str,
        what: &str,
    ) -> Result<String, ConfigError> {
        let s = self.string_arg(label)?;
        self.nonempty(what, s)?;
        Ok(s.to_string())
    }

    /// All positional arguments, all strings (`terminal-args`).
    pub(crate) fn string_list(&self) -> Result<Vec<String>, ConfigError> {
        self.args()
            .into_iter()
            .map(|(value, at)| {
                value
                    .as_string()
                    .map(str::to_string)
                    .ok_or_else(|| self.wrong_type_at(at, "argument", "a string"))
            })
            .collect()
    }

    /// `s` must not be blank; `what` names it in the error.
    pub(crate) fn nonempty(&self, what: &str, s: &str) -> Result<(), ConfigError> {
        if s.trim().is_empty() {
            return Err(self.invalid(what, "must not be empty".to_string()));
        }
        Ok(())
    }

    // ---- properties ---------------------------------------------------------------------

    /// Rejects any property outside `allowed`.
    pub(crate) fn allow_properties(&self, allowed: &[&str]) -> Result<(), ConfigError> {
        for entry in self.node.entries() {
            if let Some(key) = entry.name()
                && !allowed.contains(&key.value())
            {
                return Err(ConfigError::UnknownProperty {
                    at: locate(self.text, entry.span().offset()),
                    node: self.node_name(),
                    name: key.value().to_string(),
                });
            }
        }
        Ok(())
    }

    /// Rejects any property (for nodes that take none).
    pub(crate) fn no_properties(&self) -> Result<(), ConfigError> {
        self.allow_properties(&[])
    }

    /// Exactly two arguments, an integer then a string (`palette 1 "#f62b5a"`), with the
    /// integer's location.
    pub(crate) fn int_string_args(
        &self,
        labels: [&'static str; 2],
    ) -> Result<(i128, Location, &'a str), ConfigError> {
        let all = self.args();
        let (Some((n, n_at)), Some((s, s_at))) = (all.first(), all.get(1)) else {
            return Err(self.missing(if all.is_empty() { labels[0] } else { labels[1] }));
        };
        if let Some((_, at)) = all.get(2) {
            return Err(self.unexpected_at(*at));
        }
        let n = n
            .as_integer()
            .ok_or_else(|| self.wrong_type_at(*n_at, "argument 1", "an integer"))?;
        let s = s
            .as_string()
            .ok_or_else(|| self.wrong_type_at(*s_at, "argument 2", "a string"))?;
        Ok((n, *n_at, s))
    }

    /// A string property `key`, if present, with its location; `expected` words a type error.
    pub(crate) fn string_prop(
        &self,
        key: &str,
        expected: &'static str,
    ) -> Result<Option<(&'a str, Location)>, ConfigError> {
        let Some(entry) = self.node.entry(key) else {
            return Ok(None);
        };
        let at = locate(self.text, entry.span().offset());
        let s = entry
            .value()
            .as_string()
            .ok_or_else(|| self.wrong_type_at(at, &format!("property `{key}`"), expected))?;
        Ok(Some((s, at)))
    }

    // ---- children -----------------------------------------------------------------------

    /// Iterates the children of a block node under `rules`. The block itself must be
    /// property-free, and argument-free unless `rules.block_args` leaves its arguments to the
    /// caller. A child whose name is not in `rules.repeatable` may appear once; a second
    /// occurrence is [`ConfigError::Duplicate`] at that second child, and under
    /// [`ChildProps::Strict`] a property on a non-exempt child is an `UnknownProperty`, both
    /// raised before the caller sees the child.
    pub(crate) fn children(&self, rules: ChildRules) -> Result<Children<'a>, ConfigError> {
        self.no_properties()?;
        if !rules.block_args {
            self.no_args()?;
        }
        let nodes = self.node.children().map_or(&[][..], KdlDocument::nodes);
        Ok(Children::new(
            self.text,
            nodes,
            rules.repeatable,
            rules.child_props,
        ))
    }
}

/// Whether the children of a block may carry properties.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ChildProps {
    /// Any child may carry properties (the caller validates them).
    Any,
    /// Only the children named here may carry properties (`&[]`: none).
    Strict(&'static [&'static str]),
}

/// The rules [`NodeReader::children`] applies to a block and its children.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ChildRules {
    /// Child names that may repeat; every other name may appear once.
    pub(crate) repeatable: &'static [&'static str],
    /// Whether the block node keeps its own arguments for the caller (`output "DP-1" { … }`).
    pub(crate) block_args: bool,
    /// Which children may carry properties.
    pub(crate) child_props: ChildProps,
}

impl ChildRules {
    /// An argument-free block whose children may carry any property.
    pub(crate) const fn loose(repeatable: &'static [&'static str]) -> Self {
        Self {
            repeatable,
            block_args: false,
            child_props: ChildProps::Any,
        }
    }

    /// An argument-free block whose children are property-free except those named in `exempt`.
    pub(crate) const fn strict(
        repeatable: &'static [&'static str],
        exempt: &'static [&'static str],
    ) -> Self {
        Self {
            repeatable,
            block_args: false,
            child_props: ChildProps::Strict(exempt),
        }
    }

    /// The same rules, leaving the block node's own arguments to the caller.
    pub(crate) const fn keeping_args(self) -> Self {
        Self {
            block_args: true,
            ..self
        }
    }
}

/// The once-only child iterator behind [`NodeReader::children`] (also used for the top level).
pub(crate) struct Children<'a> {
    text: &'a str,
    nodes: std::slice::Iter<'a, KdlNode>,
    repeatable: &'static [&'static str],
    child_props: ChildProps,
    seen: Vec<&'a str>,
}

impl<'a> Children<'a> {
    /// `child_props` decides which children may carry properties.
    pub(crate) fn new(
        text: &'a str,
        nodes: &'a [KdlNode],
        repeatable: &'static [&'static str],
        child_props: ChildProps,
    ) -> Self {
        Self {
            text,
            nodes: nodes.iter(),
            repeatable,
            child_props,
            seen: Vec::new(),
        }
    }
}

impl<'a> Iterator for Children<'a> {
    type Item = Result<NodeReader<'a>, ConfigError>;

    fn next(&mut self) -> Option<Self::Item> {
        let reader = NodeReader::new(self.text, self.nodes.next()?);
        let name = reader.name();
        if !self.repeatable.contains(&name) {
            if self.seen.contains(&name) {
                return Some(Err(ConfigError::Duplicate {
                    at: reader.at(),
                    name: name.to_string(),
                }));
            }
            self.seen.push(name);
        }
        if let ChildProps::Strict(exempt) = self.child_props
            && !exempt.contains(&name)
            && let Err(err) = reader.no_properties()
        {
            return Some(Err(err));
        }
        Some(Ok(reader))
    }
}

#[cfg(test)]
mod tests;
