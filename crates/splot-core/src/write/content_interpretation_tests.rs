// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::headers::content_interpretation::{
        ColorPrimariesTriple, ExtendedSampleAspectRatio, ScanTypeIdc, parse_content_interpretation,
    };
    use crate::span::ByteOffset;

    fn round_trip(ci: &ContentInterpretation) {
        let mut w = BitWriter::new();
        write_content_interpretation(&mut w, ci).unwrap();
        assert_eq!(
            &parse_content_interpretation(&mut BitReader::new(&w.into_bytes(), ByteOffset::new(0)))
                .unwrap(),
            ci
        );
    }

    fn minimal(scan_type: u8, reserved_2bit: u8) -> ContentInterpretation {
        ContentInterpretation {
            scan_type_idc: ScanTypeIdc::from_bits(scan_type),
            color_description: None,
            chroma_sample_position: None,
            aspect_ratio: None,
            timing_info: None,
            reserved_2bit,
        }
    }

    #[test]
    fn content_interpretation_round_trips_and_rejects() {
        round_trip(&minimal(0, 0));
        round_trip(&minimal(3, 2));

        let mut full = minimal(1, 0);
        full.color_description = Some(ColorDescription {
            color_description_idc: 0,
            primaries: Some(ColorPrimariesTriple {
                color_primaries: 1,
                transfer_characteristics: 13,
                matrix_coefficients: 6,
            }),
            full_range_flag: true,
        });
        full.chroma_sample_position = Some(ChromaSamplePosition { top: 3, bottom: 3 });
        full.aspect_ratio = Some(AspectRatioInfo {
            aspect_ratio_idc: 255,
            extended_sar: Some(ExtendedSampleAspectRatio {
                sar_width: 16,
                sar_height: 9,
            }),
        });
        round_trip(&full);

        let mut bad_res = minimal(0, 4);
        bad_res.reserved_2bit = 4;
        let mut bad_color = minimal(0, 0);
        bad_color.color_description = Some(ColorDescription {
            color_description_idc: 2,
            primaries: Some(ColorPrimariesTriple {
                color_primaries: 1,
                transfer_characteristics: 1,
                matrix_coefficients: 1,
            }),
            full_range_flag: false,
        });
        let mut bad_sar = minimal(0, 0);
        bad_sar.aspect_ratio = Some(AspectRatioInfo {
            aspect_ratio_idc: 1,
            extended_sar: Some(ExtendedSampleAspectRatio {
                sar_width: 1,
                sar_height: 1,
            }),
        });
        for bad in [bad_res, bad_color, bad_sar] {
            let mut w = BitWriter::new();
            assert!(write_content_interpretation(&mut w, &bad).is_err());
            assert_eq!(w.bit_len(), 0);
        }
    }
}
