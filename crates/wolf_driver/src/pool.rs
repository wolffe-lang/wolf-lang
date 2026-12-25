//! The compiler's worker pool (wolf-lang#1487).
//!
//! A build that runs N compiles at once says so with `WOLF_JOBS=N`, and each
//! compile then takes its share of the CPUs, `max(1, CPUs / N)` threads,
//! instead of a pool as large as the machine in every one of them. Unset, or
//! 1, nothing changes: rayon sizes its pool itself, from `RAYON_NUM_THREADS`
//! when that is set and otherwise from every CPU. `RAYON_NUM_THREADS` (and the
//! older `RAYON_RS_NUM_CPUS`) still win over `WOLF_JOBS`. A `WOLF_JOBS` that is
//! not a whole number from 1 up is refused: the build's environment is wrong,
//! and a silent fallback would hide it.
//!
//! [`configure`] runs once, at the top of `main`, before anything parallel.
use std::sync::OnceLock;

/// Why the pool has the size it has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Reason {
    /// A rayon variable set to a positive number; rayon reads it itself.
    Rayon { var: &'static str, threads: usize },
    /// `WOLF_JOBS=jobs`: this compile is one of `jobs` running at once.
    Jobs { jobs: usize, cpus: usize },
    /// No variable: every CPU, as rayon decides by default.
    Machine { cpus: usize },
}

/// The pool this process runs with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pool {
    pub threads: usize,
    pub reason: Reason,
}

static DECIDED: OnceLock<Pool> = OnceLock::new();

/// The variable rayon takes its thread count from, by its own rule:
/// `RAYON_NUM_THREADS` comes first, and only when it is unset or not a number
/// is the older `RAYON_RS_NUM_CPUS` read. A 0 asks for rayon's default, every
/// CPU, so a 0 in the first hides a count in the second; that case is the
/// count 0 here. `None` when neither variable asks for a count.
fn rayon_variable(
    num_threads: Option<&str>,
    rs_num_cpus: Option<&str>,
) -> Option<(&'static str, usize)> {
    let number = |value: Option<&str>| value.and_then(|v| v.parse::<usize>().ok());
    match (number(num_threads), number(rs_num_cpus)) {
        (Some(0), Some(1..)) => Some(("RAYON_NUM_THREADS", 0)),
        (Some(n @ 1..), _) => Some(("RAYON_NUM_THREADS", n)),
        (None, Some(n @ 1..)) => Some(("RAYON_RS_NUM_CPUS", n)),
        _ => None,
    }
}

/// Decide the pool. `rayon` is what [`rayon_variable`] found (a count of 0
/// leaves the pool to rayon at every CPU, and `WOLF_JOBS` is not used), `jobs`
/// the raw `WOLF_JOBS`, `cpus` the machine's available parallelism. Pure, so
/// the rules are tested without the environment.
pub(crate) fn decide(
    rayon: Option<(&'static str, usize)>,
    jobs: Option<&str>,
    cpus: usize,
) -> Result<Pool, String> {
    let cpus = cpus.max(1);
    let jobs = match jobs {
        None => None,
        Some(value) => match value.parse::<usize>() {
            Ok(n) if n >= 1 => Some(n),
            Err(e) if *e.kind() == std::num::IntErrorKind::PosOverflow => Some(usize::MAX),
            _ => {
                return Err(format!(
                    "wolf: WOLF_JOBS must be the number of compiles the build runs at once, \
                     a whole number from 1 up; got `{value}`"
                ));
            }
        },
    };
    if let Some((_, 0)) = rayon {
        return Ok(Pool {
            threads: cpus,
            reason: Reason::Machine { cpus },
        });
    }
    if let Some((var, threads)) = rayon {
        return Ok(Pool {
            threads,
            reason: Reason::Rayon { var, threads },
        });
    }
    Ok(match jobs {
        Some(n) => Pool {
            threads: (cpus / n).max(1),
            reason: Reason::Jobs { jobs: n, cpus },
        },
        None => Pool {
            threads: cpus,
            reason: Reason::Machine { cpus },
        },
    })
}

/// Read the variables once, refuse a malformed `WOLF_JOBS` (exit 2), and build
/// rayon's global pool when `WOLF_JOBS` asks for fewer threads than the CPUs
/// (a host that cannot start it is refused too, exit 2). In every other case
/// the pool is left to rayon, exactly as before.
pub(crate) fn configure() {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let rayon = rayon_variable(
        std::env::var("RAYON_NUM_THREADS").ok().as_deref(),
        std::env::var("RAYON_RS_NUM_CPUS").ok().as_deref(),
    );
    let jobs = std::env::var_os("WOLF_JOBS").map(|v| v.to_string_lossy().into_owned());
    match decide(rayon, jobs.as_deref(), cpus) {
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
        Ok(pool) => {
            if matches!(pool.reason, Reason::Jobs { .. }) && pool.threads < cpus {
                // Nothing parallel has run before `main` calls this, so a
                // failure is the host refusing a thread. Left alone, it would
                // end the first parallel phase in a panic.
                if let Err(error) = rayon::ThreadPoolBuilder::new()
                    .num_threads(pool.threads)
                    .build_global()
                {
                    eprintln!("wolf: cannot start the {}: {error}", describe_pool(&pool));
                    std::process::exit(2);
                }
            }
            let _ = DECIDED.set(pool);
        }
    }
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

/// The `--verbose` words for a pool: `worker pool of T threads (reason)`.
/// No `: ` inside, so the `wolf build: <unit>: <verdict>` scrapers pass it by.
pub(crate) fn describe_pool(pool: &Pool) -> String {
    let reason = match &pool.reason {
        Reason::Rayon { var, threads } => format!("{var}={threads}"),
        Reason::Jobs { jobs, cpus } => format!("WOLF_JOBS={jobs} on {}", plural(*cpus, "CPU")),
        Reason::Machine { cpus } => format!("this machine's {}", plural(*cpus, "CPU")),
    };
    format!(
        "worker pool of {} ({reason})",
        plural(pool.threads, "thread")
    )
}

/// The `--verbose` line's words for this process, or `None` when
/// [`configure`] has not run.
pub(crate) fn describe() -> Option<String> {
    DECIDED.get().map(describe_pool)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_variable_keeps_every_cpu() {
        assert_eq!(
            decide(None, None, 16),
            Ok(Pool {
                threads: 16,
                reason: Reason::Machine { cpus: 16 }
            })
        );
    }

    #[test]
    fn jobs_divide_the_cpus() {
        assert_eq!(decide(None, Some("4"), 16).unwrap().threads, 4);
        assert_eq!(decide(None, Some("3"), 16).unwrap().threads, 5);
        assert_eq!(
            decide(None, Some("2"), 16).unwrap().reason,
            Reason::Jobs { jobs: 2, cpus: 16 }
        );
    }

    #[test]
    fn more_jobs_than_cpus_gives_one_thread() {
        assert_eq!(decide(None, Some("64"), 16).unwrap().threads, 1);
        assert_eq!(decide(None, Some("17"), 16).unwrap().threads, 1);
    }

    #[test]
    fn one_job_keeps_every_cpu() {
        assert_eq!(
            decide(None, Some("1"), 16),
            Ok(Pool {
                threads: 16,
                reason: Reason::Jobs { jobs: 1, cpus: 16 }
            })
        );
    }

    #[test]
    fn a_rayon_variable_wins_over_jobs() {
        assert_eq!(
            decide(Some(("RAYON_NUM_THREADS", 3)), Some("4"), 16),
            Ok(Pool {
                threads: 3,
                reason: Reason::Rayon {
                    var: "RAYON_NUM_THREADS",
                    threads: 3
                }
            })
        );
    }

    #[test]
    fn rayon_reads_its_variables_in_its_own_order() {
        let new = "RAYON_NUM_THREADS";
        let old = "RAYON_RS_NUM_CPUS";
        for (num_threads, rs_num_cpus, want) in [
            (None, None, None),
            (Some("3"), None, Some((new, 3))),
            (Some("3"), Some("5"), Some((new, 3))),
            (None, Some("5"), Some((old, 5))),
            (Some("x"), Some("5"), Some((old, 5))),
            (Some(""), Some("5"), Some((old, 5))),
            (Some("0"), Some("5"), Some((new, 0))),
            (Some("0"), None, None),
            (Some("0"), Some("0"), None),
            (None, Some("0"), None),
        ] {
            assert_eq!(
                rayon_variable(num_threads, rs_num_cpus),
                want,
                "{new}={num_threads:?} {old}={rs_num_cpus:?}"
            );
        }
    }

    #[test]
    fn a_hidden_rayon_count_is_every_cpu() {
        assert_eq!(
            decide(Some(("RAYON_NUM_THREADS", 0)), None, 16),
            Ok(Pool {
                threads: 16,
                reason: Reason::Machine { cpus: 16 }
            })
        );
    }

    #[test]
    fn a_count_too_large_to_parse_is_refused() {
        // One past the largest count of a 64-bit host.
        let err = decide(None, Some("18446744073709551616"), 16).unwrap_err();
        assert!(err.contains("`18446744073709551616`"), "{err}");
        let most = usize::MAX.to_string();
        assert_eq!(decide(None, Some(&most), 16).unwrap().threads, 1);
    }

    #[test]
    fn malformed_jobs_are_refused_even_beside_rayon() {
        for value in ["0", "-1", "x", "", "2.5", " 4", "4 "] {
            for rayon in [None, Some(("RAYON_NUM_THREADS", 3))] {
                let err = decide(rayon, Some(value), 16).unwrap_err();
                assert!(err.contains("WOLF_JOBS"), "{err}");
                assert!(err.contains(&format!("`{value}`")), "{err}");
            }
        }
    }

    #[test]
    fn no_cpu_count_counts_as_one_cpu() {
        assert_eq!(
            decide(None, Some("2"), 0),
            Ok(Pool {
                threads: 1,
                reason: Reason::Jobs { jobs: 2, cpus: 1 }
            })
        );
    }

    #[test]
    fn the_verbose_words() {
        let words = |rayon, jobs, cpus| describe_pool(&decide(rayon, jobs, cpus).unwrap());
        assert_eq!(
            words(None, None, 16),
            "worker pool of 16 threads (this machine's 16 CPUs)"
        );
        assert_eq!(
            words(None, None, 1),
            "worker pool of 1 thread (this machine's 1 CPU)"
        );
        assert_eq!(
            words(None, Some("16"), 16),
            "worker pool of 1 thread (WOLF_JOBS=16 on 16 CPUs)"
        );
        assert_eq!(
            words(Some(("RAYON_RS_NUM_CPUS", 2)), None, 16),
            "worker pool of 2 threads (RAYON_RS_NUM_CPUS=2)"
        );
        assert!(!words(None, Some("3"), 8).contains(": "));
    }
}
