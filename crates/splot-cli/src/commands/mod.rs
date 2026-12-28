// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! CLI subcommand implementations and shared helpers.

macro_rules! ser_kv { ($m:ident; $($k:literal => $v:expr),* $(,)?) => { $($m.serialize_entry($k, &$v)?;)* }; }
macro_rules! ser_opt { ($m:ident; $($k:literal => $v:expr),* $(,)?) => { $(if let Some(ref v) = $v { $m.serialize_entry($k, v)?; })* }; }

mod atlas;
pub(crate) mod compose;
pub(crate) mod decode;
pub(crate) mod encode;
pub(crate) mod explain;
pub(crate) mod inspect;
pub(crate) mod mux;
pub(crate) mod presets;
pub(crate) mod validate;
pub(crate) mod xpsnr;
