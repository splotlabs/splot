// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Conformance vectors as lists of OBUs.

use splot_parser::UnitReader;
use splot_parser::splot_core::span::ByteOffset;
use splot_parser::splot_core::types::ObuType;
use std::path::{Path, PathBuf};

/// The folder of the conformance vectors.
pub fn vectors() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/conformance/vectors")
}

/// The units of a valid vector, each as a list of complete OBUs with their length prefixes.
pub fn units(name: &str) -> Vec<Vec<Vec<u8>>> {
    let file = std::fs::File::open(vectors().join("valid").join(name)).unwrap();
    let (mut reader, mut units) = (UnitReader::new(file), Vec::new());
    while let Some(unit) = reader.next_unit().unwrap() {
        let mut obus = unit.obus();
        let mut start = obus.offset();
        let mut list = Vec::new();
        while let Some(obu) = obus.next() {
            obu.unwrap();
            let at = |o: ByteOffset| usize::try_from(o.get() - unit.offset.get()).unwrap();
            list.push(unit.bytes[at(start)..at(obus.offset())].to_vec());
            start = obus.offset();
        }
        units.push(list);
    }
    units
}

/// The type of the first OBU.
pub fn obu_type(obu: &[u8]) -> ObuType {
    let mut obus = splot_parser::Obus::new(obu, ByteOffset::new(0));
    obus.next().unwrap().unwrap().header.obu_type
}
