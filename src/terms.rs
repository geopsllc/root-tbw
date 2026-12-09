//! A validator's reward-sharing terms and the intervals the network measures them in
//! (heartwood-core docs/spec/indexer.md, section 6). Pure functions over protocol time: seconds
//! since the network epoch, as in a block's `timestamp_seconds`.
//!
//! A `SHARE_DECLARE` in a block at time τ with length D (1 or 7 days) takes effect at the first
//! multiple of D that is at least 24 hours after τ. Intervals are [c, c + D) under the terms in
//! force at their start; one ends at c + D, and its receipt window (when payments count for it)
//! is [c, c + 2D): the interval and one interval of grace.

pub const DAY: i64 = 86_400;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Declaration {
    /// block time, protocol seconds
    pub at: i64,
    pub share_bp: u16,
    pub days: u8,
    pub payout: String,
}

impl Declaration {
    pub fn length(&self) -> i64 {
        i64::from(self.days) * DAY
    }
    /// First interval start of its own grid at least 24 hours after its block.
    pub fn effective(&self) -> i64 {
        let d = self.length();
        (self.at + DAY + d - 1).div_euclid(d) * d
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Interval {
    pub start: i64,
    pub end: i64,
    pub share_bp: u16,
    pub days: u8,
    pub payout: String,
}

impl Interval {
    /// The last moment a payment still counts for this interval (exclusive).
    pub fn window_end(&self) -> i64 {
        self.end + (self.end - self.start)
    }
}

/// The terms in force at `t`: the latest declaration in block order with effective time <= t.
pub fn in_force(decls: &[Declaration], t: i64) -> Option<&Declaration> {
    decls.iter().filter(|d| d.effective() <= t).last()
}

/// Every interval that has ended by `now` (spec 6.2), oldest first.
pub fn ended(decls: &[Declaration], now: i64) -> Vec<Interval> {
    let mut out = Vec::new();
    let mut c = 0i64;
    loop {
        let Some(d) = in_force(decls, c) else {
            match decls.iter().map(Declaration::effective).filter(|e| *e > c).min() {
                Some(e) => {
                    c = e;
                    continue;
                }
                None => return out,
            }
        };
        let len = d.length();
        if c + len > now {
            return out;
        }
        out.push(Interval { start: c, end: c + len, share_bp: d.share_bp, days: d.days, payout: d.payout.clone() });
        c += len;
    }
}

/// The interval running at `now`, if terms are in force (or take effect) by then.
pub fn current(decls: &[Declaration], now: i64) -> Option<Interval> {
    let c = ended(decls, now).last().map(|i| i.end).or_else(|| decls.iter().map(Declaration::effective).min())?;
    if c > now {
        return None;
    }
    let d = in_force(decls, c)?;
    Some(Interval { start: c, end: c + d.length(), share_bp: d.share_bp, days: d.days, payout: d.payout.clone() })
}

/// The next time terms change: a declaration that is not in force yet.
pub fn pending(decls: &[Declaration], now: i64) -> Option<&Declaration> {
    decls.iter().filter(|d| d.effective() > now).last()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decl(at: i64, bp: u16, days: u8) -> Declaration {
        Declaration { at, share_bp: bp, days, payout: "P".into() }
    }

    #[test]
    fn spec_terms_change_example() {
        // indexer.md 6.6 "Terms changes": daily terms at 100,000, weekly at 3 days + 5,000
        let ds = vec![decl(100_000, 2000, 1), decl(3 * DAY + 5_000, 2000, 7)];
        assert_eq!(ds[0].effective(), 259_200);
        assert_eq!(ds[1].effective(), 604_800);
        let iv = ended(&ds, 1_209_600);
        let bounds: Vec<(i64, i64)> = iv.iter().map(|i| (i.start, i.end)).collect();
        assert_eq!(bounds, vec![(259_200, 345_600), (345_600, 432_000), (432_000, 518_400), (518_400, 604_800), (604_800, 1_209_600)]);
        assert_eq!(iv[4].days, 7);
        // the weekly interval has not ended one second earlier
        assert_eq!(ended(&ds, 1_209_599).len(), 4);
        let cur = current(&ds, 700_000).unwrap();
        assert_eq!((cur.start, cur.end, cur.days), (604_800, 1_209_600, 7));
        assert_eq!(cur.window_end(), 1_814_400);
    }

    #[test]
    fn spec_one_interval_example() {
        // indexer.md 6.6 "One interval": daily terms, interval 20 is [1,728,000, 1,814,400) and its
        // receipt window ends at 1,900,800
        let ds = vec![decl(0, 2000, 1)];
        assert_eq!(ds[0].effective(), DAY);
        let iv = ended(&ds, 1_814_400);
        let k20 = iv.iter().find(|i| i.start == 1_728_000).unwrap();
        assert_eq!((k20.end, k20.window_end()), (1_814_400, 1_900_800));
    }

    #[test]
    fn exact_boundaries_and_no_terms() {
        // a block exactly 24 h before a grid line takes effect on that line
        assert_eq!(decl(DAY, 100, 1).effective(), 2 * DAY);
        assert_eq!(decl(DAY + 1, 100, 1).effective(), 3 * DAY);
        assert!(ended(&[], 10 * DAY).is_empty());
        assert!(current(&[], 10 * DAY).is_none());
        // declared, not in force yet
        let ds = vec![decl(5 * DAY, 100, 1)];
        assert!(current(&ds, 5 * DAY + 10).is_none());
        assert_eq!(pending(&ds, 5 * DAY + 10).unwrap().effective(), 6 * DAY);
        assert_eq!(current(&ds, 6 * DAY).unwrap().start, 6 * DAY);
        // a later declaration replaces the share from its effective interval on
        let ds = vec![decl(0, 100, 1), decl(3 * DAY + 10, 9000, 1)];
        let iv = ended(&ds, 7 * DAY);
        assert_eq!(iv.iter().map(|i| i.share_bp).collect::<Vec<_>>(), vec![100, 100, 100, 100, 9000, 9000]);
        // a share of 0 still has intervals (nothing is owed)
        let ds = vec![decl(0, 0, 1)];
        assert_eq!(ended(&ds, 3 * DAY).len(), 2);
    }
}
