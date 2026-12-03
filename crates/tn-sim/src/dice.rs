//! Dice for the referee (design §8.2): `roll(expr, reason)`.
//!
//! Expressions are sums of terms: `NdM` (N defaults to 1), optionally keeping
//! the highest or lowest K (`2d20kh1`, `4d6kl3`), and plain numbers, joined by
//! `+` and `-`. Examples: `d20+3`, `2d6-1`, `2d20kh1+5`, `3d6`.

use std::fmt::Write as _;

/// The outcome of one roll, as recorded in the log.
#[derive(Clone, Debug, PartialEq)]
pub struct Roll {
    pub expr: String,
    pub total: i64,
    /// A readable breakdown, e.g. "2d6 [3, 5] + 1 = 9".
    pub detail: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Keep {
    All,
    High(u32),
    Low(u32),
}

#[derive(Clone, Debug, PartialEq)]
enum Term {
    Dice { n: u32, sides: u32, keep: Keep },
    Flat(i64),
}

fn parse(expr: &str) -> Result<Vec<(i64, Term)>, String> {
    let s: String = expr
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_lowercase();
    if s.is_empty() {
        return Err("empty dice expression".into());
    }
    let mut terms = Vec::new();
    let mut sign = 1i64;
    let mut cur = String::new();
    let mut push = |sign: i64, t: &str| -> Result<(), String> {
        if t.is_empty() {
            return Err(format!("bad dice expression {expr:?}"));
        }
        terms.push((
            sign,
            term(t).ok_or_else(|| format!("bad dice term {t:?} in {expr:?}"))?,
        ));
        Ok(())
    };
    for (i, c) in s.chars().enumerate() {
        if c == '+' || c == '-' {
            // A leading sign is fine; a doubled one leaves an empty term.
            if i > 0 {
                push(sign, &cur)?;
                cur.clear();
            }
            sign = if c == '-' { -1 } else { 1 };
        } else {
            cur.push(c);
        }
    }
    push(sign, &cur)?;
    if terms.len() > 10 {
        return Err("too many terms".into());
    }
    Ok(terms)
}

fn term(t: &str) -> Option<Term> {
    if let Ok(n) = t.parse::<i64>() {
        return Some(Term::Flat(n));
    }
    let (n, rest) = t.split_once('d')?;
    let n: u32 = if n.is_empty() { 1 } else { n.parse().ok()? };
    let (sides, keep) = if let Some((a, k)) = rest.split_once("kh") {
        (a, Keep::High(k.parse().ok()?))
    } else if let Some((a, k)) = rest.split_once("kl") {
        (a, Keep::Low(k.parse().ok()?))
    } else {
        (rest, Keep::All)
    };
    let sides: u32 = sides.parse().ok()?;
    if n == 0 || n > 100 || !(2..=1000).contains(&sides) {
        return None;
    }
    match keep {
        Keep::High(k) | Keep::Low(k) if k == 0 || k > n => None,
        _ => Some(Term::Dice { n, sides, keep }),
    }
}

/// Roll `expr`, drawing each die from `die(sides)`, which returns 1..=sides.
pub fn roll_with(expr: &str, die: &mut dyn FnMut(u32) -> u32) -> Result<Roll, String> {
    let terms = parse(expr)?;
    let mut total = 0i64;
    let mut detail = String::new();
    for (i, (sign, t)) in terms.iter().enumerate() {
        if i > 0 || *sign < 0 {
            detail.push_str(if *sign < 0 { " - " } else { " + " });
        }
        match t {
            Term::Flat(n) => {
                total += sign * n;
                let _ = write!(detail, "{n}");
            }
            Term::Dice { n, sides, keep } => {
                let rolls: Vec<u32> = (0..*n).map(|_| die(*sides).clamp(1, *sides)).collect();
                let mut sorted = rolls.clone();
                sorted.sort_unstable();
                let kept: Vec<u32> = match keep {
                    Keep::All => sorted.clone(),
                    Keep::High(k) => sorted[sorted.len() - *k as usize..].to_vec(),
                    Keep::Low(k) => sorted[..*k as usize].to_vec(),
                };
                let sum: i64 = kept.iter().map(|r| *r as i64).sum();
                total += sign * sum;
                let label = match keep {
                    Keep::All => format!("{n}d{sides}"),
                    Keep::High(k) => format!("{n}d{sides}kh{k}"),
                    Keep::Low(k) => format!("{n}d{sides}kl{k}"),
                };
                let shown: Vec<String> = rolls.iter().map(u32::to_string).collect();
                let _ = write!(detail, "{label} [{}]", shown.join(", "));
            }
        }
    }
    let _ = write!(detail, " = {total}");
    Ok(Roll {
        expr: expr.trim().to_owned(),
        total,
        detail,
    })
}

/// Roll `expr` with fresh randomness.
pub fn roll(expr: &str) -> Result<Roll, String> {
    let mut state = (ulid::Ulid::new().random() as u64) | 1;
    let mut die = |sides: u32| {
        // xorshift64*
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let r = state.wrapping_mul(0x2545F4914F6CDD1D);
        ((r >> 32) % sides as u64) as u32 + 1
    };
    roll_with(expr, &mut die)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed(values: &[u32]) -> impl FnMut(u32) -> u32 + '_ {
        let mut i = 0;
        move |_| {
            let v = values[i % values.len()];
            i += 1;
            v
        }
    }

    #[test]
    fn expressions() {
        let r = roll_with("2d6+1", &mut fixed(&[3, 5])).unwrap();
        assert_eq!(r.total, 9);
        assert_eq!(r.detail, "2d6 [3, 5] + 1 = 9");
        let r = roll_with("d20 - 2", &mut fixed(&[11])).unwrap();
        assert_eq!(r.total, 9);
        let r = roll_with("2d20kh1+5", &mut fixed(&[4, 17])).unwrap();
        assert_eq!(r.total, 22);
        let r = roll_with("4d6kl3", &mut fixed(&[6, 1, 2, 3])).unwrap();
        assert_eq!(r.total, 6);
        let r = roll_with("-1+d4", &mut fixed(&[4])).unwrap();
        assert_eq!(r.total, 3);
        for bad in ["", "d", "2d1", "0d6", "3d6kh4", "1d6++2", "fireball"] {
            assert!(roll_with(bad, &mut fixed(&[1])).is_err(), "{bad}");
        }
        for _ in 0..200 {
            let r = roll("1d6").unwrap();
            assert!((1..=6).contains(&r.total));
        }
    }
}
