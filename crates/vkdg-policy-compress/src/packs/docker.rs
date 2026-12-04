//! Docker log filter pack.
//!
//! Handles `docker compose logs` output, which prefixes each line with `<service> |`. Each
//! service keeps its first and last lines plus failure-looking lines, so one noisy container
//! cannot drown the others. The bytes cut are annotated with one trailing marker.

use std::collections::HashMap;

use crate::class::ContentClass;
use crate::mark::{is_signal, render, Gaps};
use crate::FilterPack;

const HEAD: usize = 2;
const TAIL: usize = 3;
const MAX_FAILURE_LINES: usize = 30;

fn service_of(line: &str) -> Option<&str> {
    line.split_once('|').map(|(service, _)| service.trim_end())
}

/// Shortens Docker (Compose) log output.
///
/// Groups lines by the service prefix (the part before `|`). Each service keeps its first 2 and
/// last 3 lines; up to 30 failure-looking lines from the middle also stay. Lines without a prefix
/// are always kept.
pub struct DockerLogPack;

impl FilterPack for DockerLogPack {
    fn id(&self) -> &'static str {
        "rtk:docker-log"
    }

    fn handles(&self) -> ContentClass {
        ContentClass::DockerLog
    }

    fn description(&self) -> &'static str {
        "Shortens docker compose logs; keeps the first 2 and last 3 lines per service and failures"
    }

    fn estimated_reduction_pct(&self) -> u8 {
        70
    }

    fn apply(&self, text: &str) -> String {
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let mut totals: HashMap<&str, usize> = HashMap::new();
        for line in &lines {
            if let Some(service) = service_of(line) {
                *totals.entry(service).or_default() += 1;
            }
        }
        let mut seen: HashMap<&str, usize> = HashMap::new();
        let mut failures = 0_usize;
        let keep: Vec<bool> = lines
            .iter()
            .map(|line| {
                let Some(service) = service_of(line) else {
                    return true;
                };
                let position = seen.entry(service).or_default();
                let index = *position;
                *position += 1;
                let total = totals.get(service).copied().unwrap_or_default();
                if index < HEAD || index + TAIL >= total {
                    return true;
                }
                if failures < MAX_FAILURE_LINES && is_signal(line) {
                    failures += 1;
                    return true;
                }
                false
            })
            .collect();
        render(&lines, &keep, Gaps::Trailing)
    }
}
