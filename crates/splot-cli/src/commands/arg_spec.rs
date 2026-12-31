// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compact table-driven `clap::Arg` builder shared by CLI subcommands.

use std::num::NonZeroU64;
use std::path::PathBuf;

use clap::builder::{
    PossibleValue, PossibleValuesParser, StringValueParser, TypedValueParser, ValueParser,
};
use clap::{Arg, ArgAction, ArgMatches, Command, Error, value_parser};

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Flag,
    PositionalPath,
    PositionalManyPath,
    Path,
    ManyPath,
    NonZeroU64,
    Range(i64, i64),
    CommaRange(i64, i64),
    Values(&'static [(&'static str, &'static str)]),
    Check(fn(&str) -> Result<(), String>),
    ManyCheck(fn(&str) -> Result<(), String>),
}

#[derive(Clone, Copy)]
pub(crate) struct Spec {
    pub(crate) id: &'static str,
    pub(crate) short: Option<char>,
    pub(crate) value_name: Option<&'static str>,
    pub(crate) heading: Option<&'static str>,
    pub(crate) help: &'static str,
    pub(crate) long_help: Option<&'static str>,
    pub(crate) hide_short: bool,
    pub(crate) required: bool,
    pub(crate) default: Option<&'static str>,
    pub(crate) requires: Option<&'static str>,
    pub(crate) requires_if: &'static [(&'static str, &'static str)],
    pub(crate) required_unless: Option<&'static str>,
    pub(crate) conflicts: &'static [&'static str],
    pub(crate) kind: Kind,
}

impl Spec {
    pub(crate) const BASE: Self = Self {
        id: "",
        short: None,
        value_name: None,
        heading: None,
        help: "",
        long_help: None,
        hide_short: false,
        required: false,
        default: None,
        requires: None,
        requires_if: &[],
        required_unless: None,
        conflicts: &[],
        kind: Kind::Flag,
    };
}

macro_rules! arg_spec {
    ($id:literal, $help:literal $(, $field:ident : $val:expr)* $(,)?) => {
        crate::commands::arg_spec::Spec { id: $id, help: $help, $($field: $val,)* ..crate::commands::arg_spec::Spec::BASE }
    };
}
macro_rules! impl_spec_args {
    ($ty:ty, $specs:expr, |$cmd:ident| $setup:expr, |$m:ident| $parse:expr $(, group: $gid:literal)?) => {
        impl clap::Args for $ty {
            $(fn group_id() -> Option<clap::Id> { Some(clap::Id::from($gid)) })?
            #[inline(never)]
            fn augment_args($cmd: clap::Command) -> clap::Command {
                crate::commands::arg_spec::add_specs($setup, $specs)
            }
            #[inline(never)]
            fn augment_args_for_update(cmd: clap::Command) -> clap::Command { Self::augment_args(cmd) }
        }
        impl clap::FromArgMatches for $ty {
            #[inline(never)]
            fn from_arg_matches(raw: &clap::ArgMatches) -> core::result::Result<Self, clap::Error> {
                let $m = crate::commands::arg_spec::Matches(raw);
                $parse
            }
            fn update_from_arg_matches(&mut self, m: &clap::ArgMatches) -> core::result::Result<(), clap::Error> {
                *self = Self::from_arg_matches(m)?;
                Ok(())
            }
        }
    };
}
pub(crate) use {arg_spec, impl_spec_args};

#[derive(Clone, Copy)]
struct Validator(Kind);

impl TypedValueParser for Validator {
    type Value = String;
    fn parse_ref(
        &self,
        cmd: &Command,
        arg: Option<&Arg>,
        val: &std::ffi::OsStr,
    ) -> Result<String, Error> {
        let kind = self.0;
        StringValueParser::new()
            .try_map(move |s| match kind {
                Kind::NonZeroU64 => s
                    .parse::<NonZeroU64>()
                    .map(|n| n.to_string())
                    .map_err(|e| e.to_string()),
                Kind::Range(lo, hi) | Kind::CommaRange(lo, hi) => match s.parse::<i64>() {
                    Ok(n) if (lo..=hi).contains(&n) => Ok(n.to_string()),
                    Ok(n) => Err(format!("{n} is not in {lo}..={hi}")),
                    Err(e) => Err(e.to_string()),
                },
                Kind::Check(f) | Kind::ManyCheck(f) => f(&s).map(|()| s),
                _ => Ok(s),
            })
            .parse_ref(cmd, arg, val)
    }
}

#[inline(never)]
pub(crate) fn add_specs(mut cmd: Command, specs: &[Spec]) -> Command {
    fn opt<T>(a: Arg, o: Option<T>, f: fn(Arg, T) -> Arg) -> Arg {
        match o {
            Some(v) => f(a, v),
            None => a,
        }
    }
    for s in specs {
        let mut a = Arg::new(s.id)
            .help(s.help)
            .hide_short_help(s.hide_short)
            .required(s.required);
        if !matches!(s.kind, Kind::PositionalPath | Kind::PositionalManyPath) {
            a = a.long(s.id);
        }
        a = opt(
            opt(
                opt(
                    opt(
                        opt(
                            opt(opt(a, s.long_help, Arg::long_help), s.short, Arg::short),
                            s.value_name,
                            Arg::value_name,
                        ),
                        s.heading,
                        Arg::help_heading,
                    ),
                    s.default,
                    Arg::default_value,
                ),
                s.requires,
                Arg::requires,
            ),
            s.required_unless,
            Arg::required_unless_present,
        );
        for &(val, other) in s.requires_if {
            a = a.requires_if(val, other);
        }
        if !s.conflicts.is_empty() {
            a = a.conflicts_with_all(s.conflicts);
        }
        let vp = || ValueParser::new(Validator(s.kind));
        a = match s.kind {
            Kind::Flag => a.action(ArgAction::SetTrue),
            Kind::PositionalPath | Kind::Path => a
                .action(ArgAction::Set)
                .value_parser(value_parser!(PathBuf)),
            Kind::PositionalManyPath | Kind::ManyPath => a
                .action(ArgAction::Append)
                .value_parser(value_parser!(PathBuf)),
            Kind::CommaRange(..) => a
                .action(ArgAction::Append)
                .value_delimiter(',')
                .value_parser(vp()),
            Kind::ManyCheck(_) => a.action(ArgAction::Append).value_parser(vp()),
            Kind::Values(vals) => a
                .action(ArgAction::Set)
                .value_parser(PossibleValuesParser::new(
                    vals.iter()
                        .map(|&(n, h)| {
                            if h.is_empty() {
                                PossibleValue::new(n)
                            } else {
                                PossibleValue::new(n).help(h)
                            }
                        })
                        .collect::<Vec<_>>(),
                )),
            _ => a.action(ArgAction::Set).value_parser(vp()),
        };
        cmd = cmd.arg(a);
    }
    cmd
}

#[derive(Clone, Copy)]
pub(crate) struct Matches<'a>(pub(crate) &'a ArgMatches);

impl<'a> Matches<'a> {
    pub(crate) fn flag(self, id: &str) -> bool {
        self.0.get_flag(id)
    }
    pub(crate) fn path(self, id: &str) -> Option<PathBuf> {
        self.0.get_one::<PathBuf>(id).cloned()
    }
    pub(crate) fn paths(self, id: &str) -> Vec<PathBuf> {
        self.0
            .get_many::<PathBuf>(id)
            .map(|v| v.cloned().collect())
            .unwrap_or_default()
    }
    pub(crate) fn str(self, id: &str) -> Option<&'a str> {
        self.0.get_one::<String>(id).map(String::as_str)
    }
    pub(crate) fn opt<T: std::str::FromStr>(self, id: &str) -> Option<T> {
        self.str(id).and_then(|s| s.parse().ok())
    }
    pub(crate) fn parsed<T>(self, id: &str, f: fn(&str) -> Result<T, String>) -> Option<T> {
        self.str(id).and_then(|s| f(s).ok())
    }
    pub(crate) fn many<T>(self, id: &str, f: fn(&str) -> Option<T>) -> Vec<T> {
        self.0
            .get_many::<String>(id)
            .map(|v| v.filter_map(|s| f(s)).collect())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranged_validator_normalizes_signed_zero() {
        let specs = [arg_spec!("preset", "", kind: Kind::Range(0, 10))];
        for arg in ["--preset=-0", "--preset=0"] {
            let m = add_specs(Command::new("t"), &specs)
                .try_get_matches_from(["t", arg])
                .expect(arg);
            assert_eq!(Matches(&m).opt::<u8>("preset"), Some(0), "{arg}");
        }
    }
}
