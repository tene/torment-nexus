//! Spending caps and the ledger the gateway checks before every call (design §15.1).

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::config::{Cap, Period};
use crate::error::LlmError;

/// What a call is for. Budget scopes match against these fields.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallContext {
    /// The role, such as `player` or `resolver`. Picks the default model profile.
    pub role: String,
    pub world: Option<String>,
    pub branch: Option<String>,
    pub actor: Option<String>,
    /// One CLI invocation or scheduler run, for per-run caps.
    pub run: Option<String>,
}

impl CallContext {
    pub fn role(role: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            ..Self::default()
        }
    }

    pub fn world(mut self, w: impl Into<String>) -> Self {
        self.world = Some(w.into());
        self
    }

    pub fn branch(mut self, b: impl Into<String>) -> Self {
        self.branch = Some(b.into());
        self
    }

    pub fn actor(mut self, a: impl Into<String>) -> Self {
        self.actor = Some(a.into());
        self
    }

    pub fn run(mut self, r: impl Into<String>) -> Self {
        self.run = Some(r.into());
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    Global,
    Role(String),
    World(String),
    Branch(String),
    Actor(String),
    Run(String),
}

impl Scope {
    pub fn parse(s: &str) -> Result<Scope, LlmError> {
        if s == "global" {
            return Ok(Scope::Global);
        }
        let (kind, val) = s.split_once(':').ok_or_else(|| {
            LlmError::Config(format!("budget scope {s:?} must be global or kind:value"))
        })?;
        let val = val.to_owned();
        Ok(match kind {
            "role" => Scope::Role(val),
            "world" => Scope::World(val),
            "branch" => Scope::Branch(val),
            "actor" => Scope::Actor(val),
            "run" => Scope::Run(val),
            _ => {
                return Err(LlmError::Config(format!(
                    "unknown budget scope kind {kind:?}"
                )));
            }
        })
    }

    pub fn matches(&self, ctx: &CallContext) -> bool {
        let eq = |field: &Option<String>, v: &str| field.as_deref() == Some(v);
        match self {
            Scope::Global => true,
            Scope::Role(r) => ctx.role == *r,
            Scope::World(w) => eq(&ctx.world, w),
            Scope::Branch(b) => eq(&ctx.branch, b),
            Scope::Actor(a) => eq(&ctx.actor, a),
            Scope::Run(r) => eq(&ctx.run, r),
        }
    }
}

/// Money actually spent by one finished call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpendRecord {
    pub at_ms: i64,
    pub cost_usd: f64,
    pub context: CallContext,
}

/// Days since 1970-01-01 to (year, month), using Howard Hinnant's civil-from-days.
fn year_month(days: i64) -> (i64, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y, m)
}

/// True if `at_ms` falls in the same period as `now_ms`.
pub fn same_period(period: Period, at_ms: i64, now_ms: i64) -> bool {
    let day = |ms: i64| ms.div_euclid(86_400_000);
    match period {
        Period::Total => true,
        Period::Daily => day(at_ms) == day(now_ms),
        Period::Monthly => year_month(day(at_ms)) == year_month(day(now_ms)),
    }
}

#[derive(Debug)]
struct ParsedCap {
    cap: Cap,
    scope: Scope,
}

/// Spend so far plus in-flight reservations, checked against every cap.
#[derive(Debug, Default)]
pub struct Ledger {
    caps: Vec<ParsedCap>,
    records: Vec<SpendRecord>,
    reservations: HashMap<u64, SpendRecord>,
    next_reservation: u64,
}

/// A hold on budget for one in-flight call. Settle it with [`Ledger::settle`].
#[derive(Debug, PartialEq, Eq)]
pub struct Reservation(u64);

impl Ledger {
    pub fn new(caps: Vec<Cap>, history: Vec<SpendRecord>) -> Result<Self, LlmError> {
        let mut l = Ledger {
            records: history,
            ..Ledger::default()
        };
        for c in caps {
            l.add_cap(c)?;
        }
        Ok(l)
    }

    pub fn add_cap(&mut self, cap: Cap) -> Result<(), LlmError> {
        let scope = Scope::parse(&cap.scope)?;
        self.caps.push(ParsedCap { cap, scope });
        Ok(())
    }

    /// Spend (including reservations) for `scope` in the period containing `now_ms`.
    pub fn spent(&self, scope: &Scope, period: Period, now_ms: i64) -> f64 {
        let relevant =
            |r: &&SpendRecord| scope.matches(&r.context) && same_period(period, r.at_ms, now_ms);
        // Start from +0.0: an empty f64 sum is -0.0, which prints as "-0.0000".
        let held = self.records.iter().chain(self.reservations.values());
        held.filter(relevant).fold(0.0, |acc, r| acc + r.cost_usd)
    }

    /// Every cap with what has been spent against it this period.
    pub fn summary(&self, now_ms: i64) -> Vec<(Cap, f64)> {
        self.caps
            .iter()
            .map(|c| (c.cap.clone(), self.spent(&c.scope, c.cap.period, now_ms)))
            .collect()
    }

    /// Reserve `amount` for a call, or refuse if any matching cap would be exceeded.
    pub fn reserve(
        &mut self,
        ctx: &CallContext,
        amount: f64,
        now_ms: i64,
    ) -> Result<Reservation, LlmError> {
        for c in self.caps.iter().filter(|c| c.scope.matches(ctx)) {
            let spent = self.spent(&c.scope, c.cap.period, now_ms);
            if spent + amount > c.cap.usd {
                return Err(LlmError::BudgetExceeded {
                    scope: c.cap.scope.clone(),
                    period: format!("{:?}", c.cap.period).to_lowercase(),
                    limit: c.cap.usd,
                    spent,
                    requested: amount,
                });
            }
        }
        let id = self.next_reservation;
        self.next_reservation += 1;
        self.reservations.insert(
            id,
            SpendRecord {
                at_ms: now_ms,
                cost_usd: amount,
                context: ctx.clone(),
            },
        );
        Ok(Reservation(id))
    }

    /// Replace a reservation with the actual cost.
    pub fn settle(&mut self, r: Reservation, actual: f64, now_ms: i64) -> SpendRecord {
        let held = self
            .reservations
            .remove(&r.0)
            .expect("reservation settled twice");
        let rec = SpendRecord {
            at_ms: now_ms,
            cost_usd: actual,
            context: held.context,
        };
        if actual > 0.0 {
            self.records.push(rec.clone());
        }
        rec
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86_400_000;

    #[test]
    fn year_month_known_dates() {
        assert_eq!(year_month(0), (1970, 1));
        // 2026-12-02 is day 20_789.
        assert_eq!(year_month(20_789), (2026, 12));
        assert_eq!(year_month(20_788 - 1), (2026, 11));
        // 2024-02-29
        assert_eq!(year_month(19_782), (2024, 2));
    }

    #[test]
    fn caps_refuse_and_reset() {
        let caps = vec![
            Cap {
                scope: "global".into(),
                period: Period::Daily,
                usd: 1.0,
            },
            Cap {
                scope: "role:narrator".into(),
                period: Period::Total,
                usd: 0.5,
            },
        ];
        let mut l = Ledger::new(caps, vec![]).unwrap();
        let now = 20_789 * DAY + 1000;
        let ctx = CallContext::role("player");
        let r = l.reserve(&ctx, 0.6, now).unwrap();
        l.settle(r, 0.6, now);
        assert!(matches!(
            l.reserve(&ctx, 0.5, now),
            Err(LlmError::BudgetExceeded { .. })
        ));
        // Next day the daily cap has reset.
        let r = l.reserve(&ctx, 0.5, now + DAY).unwrap();
        l.settle(r, 0.1, now + DAY);
        // The narrator cap is separate and total.
        let n = CallContext::role("narrator");
        let r = l.reserve(&n, 0.4, now + DAY).unwrap();
        l.settle(r, 0.4, now + DAY);
        assert!(l.reserve(&n, 0.2, now + 40 * DAY).is_err());
    }

    #[test]
    fn reservations_count_until_settled() {
        let mut l = Ledger::new(
            vec![Cap {
                scope: "global".into(),
                period: Period::Total,
                usd: 1.0,
            }],
            vec![],
        )
        .unwrap();
        let ctx = CallContext::role("x");
        let _held = l.reserve(&ctx, 0.8, 0).unwrap();
        assert!(l.reserve(&ctx, 0.3, 0).is_err());
    }

    #[test]
    fn scope_parse() {
        assert_eq!(Scope::parse("run:abc").unwrap(), Scope::Run("abc".into()));
        assert!(Scope::parse("planet:x").is_err());
        assert!(Scope::parse("nope").is_err());
    }
}
