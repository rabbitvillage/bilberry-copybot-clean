//! Reconcile descriptive lifecycle enrichment without rewriting prior records.
//! Trade changes, missing rows and changed economic values still fail closed.
use crate::{
    model::{Activity, Mode, SourceAnnotation, State},
    store::{check_overlap, pending, validate},
};
use anyhow::{Result, ensure};
use rust_decimal::Decimal;
use std::collections::BTreeSet;

pub struct VerifiedSnapshot {
    pub rows: Vec<Activity>,
    pub annotations: Vec<SourceAnnotation>,
}

pub fn verify_snapshot(
    state: &State,
    mut rows: Vec<Activity>,
    start: i64,
    end: i64,
    observed_at: i64,
) -> Result<VerifiedSnapshot> {
    ensure!(start > 0 && end >= start, "invalid reconciliation window");
    let ids: BTreeSet<_> = rows.iter().map(|r| r.id.clone()).collect();
    ensure!(
        ids.len() == rows.len(),
        "duplicate source activity identifiers"
    );
    ensure!(
        rows.iter()
            .all(|r| r.wallet == state.source_wallet && r.timestamp >= start && r.timestamp <= end),
        "source row outside account or reconciliation window"
    );
    // Reserve exact matches first; a replacement must not consume another record.
    let mut used: BTreeSet<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| {
            state.records.contains_key(&r.id)
                || state.source_queue.iter().any(|q| q.source.id == r.id)
        })
        .map(|(i, _)| i)
        .collect();
    let mut annotations = Vec::new();
    for old in state.records.values().filter(|r| {
        r.source.timestamp >= start && r.source.timestamp <= end && !ids.contains(&r.source.id)
    }) {
        let replacement = rows
            .iter()
            .enumerate()
            .find(|(i, candidate)| {
                !used.contains(i)
                    && old.status == "observed"
                    && old.intent.is_none()
                    && old.fill.is_none()
                    && old.source.outcome != candidate.outcome
                    && old.source.same_lifecycle_economics(candidate)
            })
            .map(|(i, _)| i);
        if let Some(i) = replacement {
            used.insert(i);
            if !state
                .source_annotations
                .iter()
                .any(|a| a.source_id == old.source.id && a.replacement.id == rows[i].id)
            {
                annotations.push(SourceAnnotation {
                    source_id: old.source.id.clone(),
                    observed_at,
                    replacement: rows[i].clone(),
                });
            }
            // Keep the original ledger key and execution decision. Never replay it.
            rows[i].id.clone_from(&old.source.id);
        }
    }
    check_overlap(state, &rows, start, end)?;
    Ok(VerifiedSnapshot { rows, annotations })
}

/// The caller must obtain a complete, validated API batch for this exact window.
/// Recovery changes only the halt flag and audited display annotations.
pub fn recover_dry_source(
    state: &State,
    rows: Vec<Activity>,
    overlap_seconds: i64,
    end: i64,
) -> Result<State> {
    validate(state)?;
    ensure!(
        state.mode == Mode::DryRun,
        "source recovery is dry-run only"
    );
    ensure!(
        state.halted.as_deref() == Some("source_history_changed"),
        "source recovery cannot clear another halt reason"
    );
    ensure!(
        state.reserved_cash == Decimal::ZERO && !state.records.values().any(|r| pending(&r.status)),
        "source recovery cannot clear pending execution"
    );
    ensure!(
        overlap_seconds > 0 && end >= state.watermark,
        "invalid recovery interval"
    );
    let verified = verify_snapshot(
        state,
        rows,
        (state.watermark - overlap_seconds).max(1),
        end,
        end,
    )?;
    let mut next = state.clone();
    next.source_annotations.extend(verified.annotations);
    next.halted = None;
    // Do not advance the watermark or consume any new source activity here.
    validate(&next)?;
    Ok(next)
}
