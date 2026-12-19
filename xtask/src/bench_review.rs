//! An exception is an exact change in a single deterministic counter,
//! not a new floor. The reviewed compiler commit cannot contain its own
//! ID: the PR ends with a receipt-only child of that commit. The checkout
//! must have the same tree as that child, including on a PR merge ref.
use std::collections::BTreeMap;
use std::process::Command;
use xtask::stats;

const FILE: &str = "bench/compile-exceptions.tsv";
type Groups = BTreeMap<String, Vec<f64>>;

fn read(program: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!(
            "{program} {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    String::from_utf8(out.stdout)
        .map(|s| s.trim_end_matches('\n').to_string())
        .map_err(|e| e.to_string())
}

fn valid_day(day: &str) -> bool {
    let bytes = day.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' || !bytes.is_ascii() {
        return false;
    }
    let (Ok(y), Ok(m), Ok(d)) = (
        day[..4].parse::<u32>(),
        day[5..7].parse::<u32>(),
        day[8..].parse::<u32>(),
    ) else {
        return false;
    };
    let last = match m {
        2 if y.is_multiple_of(4) && (!y.is_multiple_of(100) || y.is_multiple_of(400)) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => return false,
    };
    (1..=last).contains(&d) && format!("{y:04}-{m:02}-{d:02}") == day
}

/// Only the PR introducing the receipt and its direct fast-forward onto
/// trunk can use it. An inherited receipt is history, not standing policy.
pub fn exceptions(
    base: &Groups,
    candidate: &Groups,
    candidate_file: &str,
) -> Result<BTreeMap<String, String>, String> {
    let mut applied = BTreeMap::new();
    let env = |key: &str| std::env::var(key).map_err(|_| format!("missing {key}"));
    let event = env("GITHUB_EVENT_NAME")?;
    let tip = match event.as_str() {
        "pull_request" => "HEAD^2",
        "push" if env("GITHUB_REF")? == "refs/heads/trunk" => "HEAD",
        _ => return Ok(applied),
    };
    let git = |args: &[&str]| read("git", args);
    if git(&[
        "diff",
        "--name-only",
        "--no-renames",
        "--diff-filter=AMT",
        "HEAD^1",
        "HEAD",
        "--",
        FILE,
    ])?
    .is_empty()
    {
        return Ok(applied);
    }
    let tested = git(&["rev-parse", "HEAD"])?;
    if env("GITHUB_SHA")? != tested
        || git(&["rev-parse", &format!("{tip}^{{tree}}")])? != git(&["rev-parse", "HEAD^{tree}"])?
    {
        return Err("review does not match the tested tree".into());
    }
    let text = git(&["show", &format!("{tip}:{FILE}")])?;
    let mut lines = text.lines();
    let header = lines
        .next()
        .unwrap_or_default()
        .split('\t')
        .collect::<Vec<_>>();
    let ["review", pr, source, until, reason] = header.as_slice() else {
        return Err("invalid review header".into());
    };
    let (pr, source, until, reason) = (*pr, *source, *until, *reason);
    if !valid_day(until)
        || reason.trim().is_empty()
        || reason.chars().any(char::is_control)
        || pr
            .parse::<u64>()
            .ok()
            .is_none_or(|n| n == 0 || n.to_string() != pr)
    {
        return Err("invalid review date, PR or reason".into());
    }
    if source.len() != 40
        || !source.bytes().all(|b| b.is_ascii_hexdigit())
        || git(&["show", "-s", "--format=%P", tip])? != source
        || git(&["diff", "--name-only", source, tip])? != FILE
        || git(&["show", "-s", "--format=%s", tip])? != format!("Review compile shift for #{pr}")
        || (event == "pull_request" && env("GITHUB_REF")? != format!("refs/pull/{pr}/merge"))
    {
        return Err(format!(
            "review for #{pr} at {source} does not match this PR or commit"
        ));
    }
    let today = read("date", &["-u", "+%Y-%m-%d"])?;
    if !valid_day(&today) {
        return Err("invalid UTC date".into());
    }
    let data = std::fs::read_to_string(candidate_file).map_err(|e| e.to_string())?;
    for line in lines {
        let fields = line.split('\t').collect::<Vec<_>>();
        let ["decrease", key, old, new] = fields.as_slice() else {
            return Err(format!("invalid review row: {line}"));
        };
        let key = *key;
        let parts = key.split('/').collect::<Vec<_>>();
        if parts.len() != 4
            || parts[1] != "compile"
            || !parts[3].ends_with("_hits")
            || parts.iter().any(|part| {
                part.is_empty()
                    || !part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            })
        {
            return Err(format!("not one exact counter: {key}"));
        }
        if today.as_str() >= until {
            return Err(format!("expired review for {key} on {until} UTC"));
        }
        let (Ok(old), Ok(new)) = (old.parse::<u64>(), new.parse::<u64>()) else {
            return Err(format!("invalid review bounds for {key}"));
        };
        if new >= old || old > 1 << 53 || applied.contains_key(key) {
            return Err(format!(
                "invalid review direction, bounds or duplicate: {key}"
            ));
        }
        let a = base.get(key).map(Vec::as_slice).unwrap_or_default();
        let b = candidate.get(key).map(Vec::as_slice).unwrap_or_default();
        if a == b {
            return Ok(applied);
        }
        if a != [old as f64]
            || b != [new as f64]
            || !matches!(
                stats::compare(a, b),
                Some(stats::Verdict::Significant { .. })
            )
        {
            return Err(format!(
                "unmatched review for {key}: expected {old} -> {new}, got {a:?} -> {b:?}"
            ));
        }
        // A merge checkout stamps its own short ID, not the PR tip's.
        let mut stamped = false;
        for record in data.lines().filter(|l| !l.trim().is_empty()) {
            let row: serde_json::Value = serde_json::from_str(record).map_err(|e| e.to_string())?;
            if ["bench", "track", "lang", "metric"]
                .iter()
                .zip(&parts)
                .all(|(&k, &v)| row[k] == v)
            {
                let sha = row["commit"].as_str().unwrap_or_default();
                stamped = sha.len() >= 7 && tested.starts_with(sha) && row["unit"] == "hits";
            }
        }
        if !stamped {
            return Err(format!("unmatched candidate stamp or units for {key}"));
        }
        applied.insert(
            key.to_string(),
            format!("#{pr} {source} {old} -> {new}, expires {until} UTC: {reason}"),
        );
    }
    if applied.is_empty() {
        return Err("invalid review: no counter rows".into());
    }
    Ok(applied)
}
