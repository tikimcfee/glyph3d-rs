//! Sound OpenType layout-table inspection for whitespace-splitting safety and GPOS mark detection.
//!
//! Used by [`crate::TextShaper`]'s em-space shaping cache to verify whether splitting a long
//! pure-LTR line at ASCII spaces (`U+0020`) is provably bit-identical to unsplit shaping.

use skrifa::raw::tables::gpos::{PairPos, PositionSubtables, SinglePos};
use skrifa::raw::tables::gsub::{SingleSubst, SubstitutionSubtables};
use skrifa::raw::tables::kern::Subtable as KernSubtable;
use skrifa::raw::tables::layout::{
    ChainedSequenceContext, ClassDef, CoverageTable, SequenceContext,
};
use skrifa::raw::TableProvider;
use skrifa::{FontRef, GlyphId, GlyphId16, MetadataProvider, Tag};

const MARK_TAG: Tag = Tag::new(b"mark");
const MKMK_TAG: Tag = Tag::new(b"mkmk");

/// Returns `true` if the font defines any GPOS `mark` or `mkmk` feature.
pub(crate) fn font_has_gpos_mark_positioning(face: &FontRef<'_>) -> bool {
    let Ok(gpos) = face.gpos() else {
        return false;
    };
    let Ok(feature_list) = gpos.feature_list() else {
        return false;
    };
    feature_list.feature_records().iter().any(|record| {
        let tag = record.feature_tag();
        tag == MARK_TAG || tag == MKMK_TAG
    })
}

/// Returns `true` only when the font's ASCII space glyph (`U+0020`) participates in **no**
/// GSUB, GPOS, `kern`, or AAT (`morx`/`kerx`/`trak`) layout lookup.
///
/// Any malformed table, unmapped space glyph, AAT morphing/kerning table, or conservative
/// class-0 contextual lookup returns `false` so callers fall back to whole-line shaping and
/// guarantee `cached == uncached` bit-for-bit.
pub fn font_space_is_shaping_neutral(face: &FontRef<'_>) -> bool {
    let Some(space_glyph_id) = face.charmap().map(' ') else {
        return false;
    };
    let Ok(space_glyph_id_16) = GlyphId16::try_from(space_glyph_id) else {
        return false;
    };

    // AAT shaping/tracking tables can inspect or reposition spaces via state machines.
    if face.morx().is_ok() || face.kerx().is_ok() || face.trak().is_ok() {
        return false;
    }

    if !kern_table_is_space_neutral(face, space_glyph_id) {
        return false;
    }
    if !gsub_table_is_space_neutral(face, space_glyph_id_16) {
        return false;
    }
    if !gpos_table_is_space_neutral(face, space_glyph_id_16) {
        return false;
    }

    true
}

fn kern_table_is_space_neutral(face: &FontRef<'_>, space_glyph_id: GlyphId) -> bool {
    let Ok(kern) = face.kern() else {
        return true;
    };
    let space_raw = space_glyph_id.to_u32();
    for subtable_result in kern.subtables() {
        let Ok(subtable) = subtable_result else {
            return false;
        };
        if matches!(subtable, KernSubtable::Aat(_)) {
            return false;
        }
        let Ok(kind) = subtable.kind() else {
            return false;
        };
        match kind {
            skrifa::raw::tables::kern::SubtableKind::Format0(format0) => {
                for pair in format0.pairs() {
                    if u32::from(pair.left().to_u16()) == space_raw
                        || u32::from(pair.right().to_u16()) == space_raw
                    {
                        return false;
                    }
                }
            }
            _ => return false,
        }
    }
    true
}

fn gsub_table_is_space_neutral(face: &FontRef<'_>, space_glyph_id: GlyphId16) -> bool {
    let Ok(gsub) = face.gsub() else {
        return true;
    };
    let Ok(lookup_list) = gsub.lookup_list() else {
        return false;
    };
    for lookup_result in lookup_list.lookups().iter() {
        let Ok(lookup) = lookup_result else {
            return false;
        };
        let Ok(subtables) = lookup.subtables() else {
            return false;
        };
        let touches_space = match subtables {
            SubstitutionSubtables::Single(list) => list.iter().any(|subtable| match subtable {
                Ok(SingleSubst::Format1(table)) => {
                    coverage_contains_or_err(table.coverage(), space_glyph_id)
                }
                Ok(SingleSubst::Format2(table)) => {
                    coverage_contains_or_err(table.coverage(), space_glyph_id)
                }
                Err(_) => true,
            }),
            SubstitutionSubtables::Multiple(list) => list.iter().any(|subtable| match subtable {
                Ok(table) => coverage_contains_or_err(table.coverage(), space_glyph_id),
                Err(_) => true,
            }),
            SubstitutionSubtables::Alternate(list) => list.iter().any(|subtable| match subtable {
                Ok(table) => coverage_contains_or_err(table.coverage(), space_glyph_id),
                Err(_) => true,
            }),
            SubstitutionSubtables::Ligature(list) => {
                list.iter().any(|subtable| match subtable {
                    Ok(table) => {
                        if coverage_contains_or_err(table.coverage(), space_glyph_id) {
                            return true;
                        }
                        table
                            .ligature_sets()
                            .iter()
                            .any(|set_result| match set_result {
                                Ok(set) => set.ligatures().iter().any(|ligature_result| {
                                    match ligature_result {
                                        Ok(ligature) => ligature
                                            .component_glyph_ids()
                                            .iter()
                                            .any(|component| component.get() == space_glyph_id),
                                        Err(_) => true,
                                    }
                                }),
                                Err(_) => true,
                            })
                    }
                    Err(_) => true,
                })
            }
            SubstitutionSubtables::Contextual(list) => list.iter().any(|subtable| match subtable {
                Ok(table) => sequence_context_touches_glyph(&table, space_glyph_id),
                Err(_) => true,
            }),
            SubstitutionSubtables::ChainContextual(list) => {
                list.iter().any(|subtable| match subtable {
                    Ok(table) => chained_context_touches_glyph(&table, space_glyph_id),
                    Err(_) => true,
                })
            }
            SubstitutionSubtables::Reverse(list) => list.iter().any(|subtable| match subtable {
                Ok(table) => {
                    coverage_contains_or_err(table.coverage(), space_glyph_id)
                        || table
                            .backtrack_coverages()
                            .iter()
                            .any(|coverage| coverage_contains_or_err(coverage, space_glyph_id))
                        || table
                            .lookahead_coverages()
                            .iter()
                            .any(|coverage| coverage_contains_or_err(coverage, space_glyph_id))
                }
                Err(_) => true,
            }),
            SubstitutionSubtables::EmptyExtension => false,
        };
        if touches_space {
            return false;
        }
    }
    true
}

fn gpos_table_is_space_neutral(face: &FontRef<'_>, space_glyph_id: GlyphId16) -> bool {
    let Ok(gpos) = face.gpos() else {
        return true;
    };
    let Ok(lookup_list) = gpos.lookup_list() else {
        return false;
    };
    for lookup_result in lookup_list.lookups().iter() {
        let Ok(lookup) = lookup_result else {
            return false;
        };
        let Ok(subtables) = lookup.subtables() else {
            return false;
        };
        let touches_space = match subtables {
            PositionSubtables::Single(list) => list.iter().any(|subtable| match subtable {
                Ok(SinglePos::Format1(table)) => {
                    coverage_contains_or_err(table.coverage(), space_glyph_id)
                }
                Ok(SinglePos::Format2(table)) => {
                    coverage_contains_or_err(table.coverage(), space_glyph_id)
                }
                Err(_) => true,
            }),
            PositionSubtables::Pair(list) => list.iter().any(|subtable| match subtable {
                Ok(PairPos::Format1(table)) => {
                    if coverage_contains_or_err(table.coverage(), space_glyph_id) {
                        return true;
                    }
                    table.pair_sets().iter().any(|set_result| match set_result {
                        Ok(pair_set) => pair_set.pair_value_records().iter().any(|record_result| {
                            match record_result {
                                Ok(record) => record.second_glyph() == space_glyph_id,
                                Err(_) => true,
                            }
                        }),
                        Err(_) => true,
                    })
                }
                Ok(PairPos::Format2(table)) => {
                    if coverage_contains_or_err(table.coverage(), space_glyph_id) {
                        return true;
                    }
                    let Ok(class_def2) = table.class_def2() else {
                        return true;
                    };
                    let space_class2 = usize::from(class_def2.get(space_glyph_id));
                    // Check whether any Class1 record assigns a non-zero value record (or
                    // variable-font device/variation delta) to space's Class2 column.
                    table
                        .class1_records()
                        .iter()
                        .any(|class1_result| match class1_result {
                            Ok(class1_record) => {
                                match class1_record.class2_records().get(space_class2) {
                                    Ok(class2_record) => {
                                        !value_record_is_zero(class2_record.value_record1())
                                            || !value_record_is_zero(class2_record.value_record2())
                                    }
                                    Err(_) => true,
                                }
                            }
                            Err(_) => true,
                        })
                }
                Err(_) => true,
            }),
            PositionSubtables::Cursive(list) => list.iter().any(|subtable| match subtable {
                Ok(table) => coverage_contains_or_err(table.coverage(), space_glyph_id),
                Err(_) => true,
            }),
            PositionSubtables::MarkToBase(list) => list.iter().any(|subtable| match subtable {
                Ok(table) => {
                    coverage_contains_or_err(table.mark_coverage(), space_glyph_id)
                        || coverage_contains_or_err(table.base_coverage(), space_glyph_id)
                }
                Err(_) => true,
            }),
            PositionSubtables::MarkToLig(list) => list.iter().any(|subtable| match subtable {
                Ok(table) => {
                    coverage_contains_or_err(table.mark_coverage(), space_glyph_id)
                        || coverage_contains_or_err(table.ligature_coverage(), space_glyph_id)
                }
                Err(_) => true,
            }),
            PositionSubtables::MarkToMark(list) => list.iter().any(|subtable| match subtable {
                Ok(table) => {
                    coverage_contains_or_err(table.mark1_coverage(), space_glyph_id)
                        || coverage_contains_or_err(table.mark2_coverage(), space_glyph_id)
                }
                Err(_) => true,
            }),
            PositionSubtables::Contextual(list) => list.iter().any(|subtable| match subtable {
                Ok(table) => sequence_context_touches_glyph(&table, space_glyph_id),
                Err(_) => true,
            }),
            PositionSubtables::ChainContextual(list) => {
                list.iter().any(|subtable| match subtable {
                    Ok(table) => chained_context_touches_glyph(&table, space_glyph_id),
                    Err(_) => true,
                })
            }
            PositionSubtables::EmptyExtension => false,
        };
        if touches_space {
            return false;
        }
    }
    true
}

fn coverage_contains_or_err(
    coverage: Result<CoverageTable<'_>, skrifa::raw::ReadError>,
    glyph_id: GlyphId16,
) -> bool {
    match coverage {
        Ok(table) => table.get(glyph_id).is_some(),
        Err(_) => true,
    }
}

fn class_def_touches_or_uses_class_zero(
    class_def: Result<ClassDef<'_>, skrifa::raw::ReadError>,
    glyph_id: GlyphId16,
) -> bool {
    match class_def {
        Ok(table) => table.get(glyph_id) != 0,
        Err(_) => true,
    }
}

fn sequence_context_touches_glyph(
    context: &SequenceContext<'_>,
    space_glyph_id: GlyphId16,
) -> bool {
    match context {
        SequenceContext::Format1(table) => {
            if coverage_contains_or_err(table.coverage(), space_glyph_id) {
                return true;
            }
            table
                .seq_rule_sets()
                .iter()
                .any(|rule_set_opt| match rule_set_opt {
                    Some(Ok(rule_set)) => {
                        rule_set
                            .seq_rules()
                            .iter()
                            .any(|rule_result| match rule_result {
                                Ok(rule) => rule
                                    .input_sequence()
                                    .iter()
                                    .any(|input| input.get() == space_glyph_id),
                                Err(_) => true,
                            })
                    }
                    Some(Err(_)) => true,
                    None => false,
                })
        }
        SequenceContext::Format2(table) => {
            if coverage_contains_or_err(table.coverage(), space_glyph_id) {
                return true;
            }
            let Ok(class_def) = table.class_def() else {
                return true;
            };
            let space_class = class_def.get(space_glyph_id);
            table
                .class_seq_rule_sets()
                .iter()
                .any(|rule_set_opt| match rule_set_opt {
                    Some(Ok(rule_set)) => {
                        rule_set
                            .class_seq_rules()
                            .iter()
                            .any(|rule_result| match rule_result {
                                Ok(rule) => rule
                                    .input_sequence()
                                    .iter()
                                    .any(|input_class| input_class.get() == space_class),
                                Err(_) => true,
                            })
                    }
                    Some(Err(_)) => true,
                    None => false,
                })
        }
        SequenceContext::Format3(table) => table
            .coverages()
            .iter()
            .any(|coverage| coverage_contains_or_err(coverage, space_glyph_id)),
    }
}

fn chained_context_touches_glyph(
    context: &ChainedSequenceContext<'_>,
    space_glyph_id: GlyphId16,
) -> bool {
    match context {
        ChainedSequenceContext::Format1(table) => {
            if coverage_contains_or_err(table.coverage(), space_glyph_id) {
                return true;
            }
            table
                .chained_seq_rule_sets()
                .iter()
                .any(|rule_set_opt| match rule_set_opt {
                    Some(Ok(rule_set)) => {
                        rule_set
                            .chained_seq_rules()
                            .iter()
                            .any(|rule_result| match rule_result {
                                Ok(rule) => {
                                    rule.backtrack_sequence()
                                        .iter()
                                        .any(|glyph| glyph.get() == space_glyph_id)
                                        || rule
                                            .input_sequence()
                                            .iter()
                                            .any(|glyph| glyph.get() == space_glyph_id)
                                        || rule
                                            .lookahead_sequence()
                                            .iter()
                                            .any(|glyph| glyph.get() == space_glyph_id)
                                }
                                Err(_) => true,
                            })
                    }
                    Some(Err(_)) => true,
                    None => false,
                })
        }
        ChainedSequenceContext::Format2(table) => {
            if coverage_contains_or_err(table.coverage(), space_glyph_id)
                || class_def_touches_or_uses_class_zero(table.backtrack_class_def(), space_glyph_id)
                || class_def_touches_or_uses_class_zero(table.input_class_def(), space_glyph_id)
                || class_def_touches_or_uses_class_zero(table.lookahead_class_def(), space_glyph_id)
            {
                return true;
            }
            let (Ok(back_class_def), Ok(input_class_def), Ok(lookahead_class_def)) = (
                table.backtrack_class_def(),
                table.input_class_def(),
                table.lookahead_class_def(),
            ) else {
                return true;
            };
            let back_class = back_class_def.get(space_glyph_id);
            let input_class = input_class_def.get(space_glyph_id);
            let lookahead_class = lookahead_class_def.get(space_glyph_id);
            table
                .chained_class_seq_rule_sets()
                .iter()
                .any(|rule_set_opt| match rule_set_opt {
                    Some(Ok(rule_set)) => {
                        rule_set
                            .chained_class_seq_rules()
                            .iter()
                            .any(|rule_result| match rule_result {
                                Ok(rule) => {
                                    rule.backtrack_sequence()
                                        .iter()
                                        .any(|class_id| class_id.get() == back_class)
                                        || rule
                                            .input_sequence()
                                            .iter()
                                            .any(|class_id| class_id.get() == input_class)
                                        || rule
                                            .lookahead_sequence()
                                            .iter()
                                            .any(|class_id| class_id.get() == lookahead_class)
                                }
                                Err(_) => true,
                            })
                    }
                    Some(Err(_)) => true,
                    None => false,
                })
        }
        ChainedSequenceContext::Format3(table) => {
            table
                .backtrack_coverages()
                .iter()
                .any(|coverage| coverage_contains_or_err(coverage, space_glyph_id))
                || table
                    .input_coverages()
                    .iter()
                    .any(|coverage| coverage_contains_or_err(coverage, space_glyph_id))
                || table
                    .lookahead_coverages()
                    .iter()
                    .any(|coverage| coverage_contains_or_err(coverage, space_glyph_id))
        }
    }
}

fn value_record_is_zero(record: &skrifa::raw::tables::gpos::ValueRecord) -> bool {
    record.x_placement.is_none_or(|value| value.get() == 0)
        && record.y_placement.is_none_or(|value| value.get() == 0)
        && record.x_advance.is_none_or(|value| value.get() == 0)
        && record.y_advance.is_none_or(|value| value.get() == 0)
        && record.x_placement_device.get().is_null()
        && record.y_placement_device.get().is_null()
        && record.x_advance_device.get().is_null()
        && record.y_advance_device.get().is_null()
}
