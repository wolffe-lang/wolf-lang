//! Shared CLI syntax and reporting for checked execution budgets.

use serde_json::{Value, json};
use wolf_diag::Sources;
use wolf_mem::ubcheck::{BudgetKind, BudgetLimits, BudgetStop};

#[derive(Default)]
pub(crate) struct Flags {
    pub(crate) limits: BudgetLimits,
    steps_set: bool,
    alloc_set: bool,
}

impl Flags {
    /// `Ok(false)` leaves arguments for the command's own parser.
    pub(crate) fn take(&mut self, arg: &str) -> Result<bool, String> {
        let (name, text) = arg.split_once('=').unwrap_or((arg, ""));
        let (limit, seen) = match name {
            "--steps" => (&mut self.limits.steps, &mut self.steps_set),
            "--alloc" => (&mut self.limits.mem_bytes, &mut self.alloc_set),
            _ => return Ok(false),
        };
        if *seen {
            return Err(format!("duplicate {name}"));
        }
        *limit = if text == "none" {
            None
        } else {
            let invalid = || format!("{name} needs an unsigned decimal u64 or `none`");
            if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
                return Err(invalid());
            }
            Some(text.parse().map_err(|_| invalid())?)
        };
        *seen = true;
        Ok(true)
    }

    pub(crate) fn specified(&self) -> bool {
        self.steps_set || self.alloc_set
    }
}

pub(crate) struct Report {
    pub(crate) message: String,
    pub(crate) record: Value,
}

pub(crate) fn report(stop: BudgetStop, sources: &Sources) -> Report {
    let kind = match stop.kind {
        BudgetKind::Steps => "steps",
        BudgetKind::Allocation => "allocation",
    };
    let mut record = json!({
        "kind": kind,
        "steps_used": stop.steps_used,
        "steps_limit": stop.limits.steps,
        "allocation_bytes_used": stop.allocation_bytes_used,
        "allocation_bytes_limit": stop.limits.mem_bytes,
    });
    let limit = |value: Option<u64>| value.map_or_else(|| "none".to_string(), |n| n.to_string());
    let mut message = format!(
        "{} (steps used {}, limit {}; allocation bytes used {}, limit {}",
        stop.kind.reason(),
        stop.steps_used,
        limit(stop.limits.steps),
        stop.allocation_bytes_used,
        limit(stop.limits.mem_bytes),
    );
    if let Some(n) = stop.requested_bytes {
        record["requested_bytes"] = json!(n);
        message.push_str(&format!("; requested {n}"));
    }
    message.push(')');
    if let Some(span) = stop.span {
        record["span"] = json!([span.lo, span.hi]);
        if let Some(file) = sources.file_name(span.file) {
            record["file"] = json!(file);
            if let Some((line, col)) = sources.line_col(span.file, span.lo) {
                record["line"] = json!(line);
                record["col"] = json!(col);
                message.push_str(&format!(" at {file}:{line}:{col}"));
            }
        }
    }
    Report { message, record }
}
