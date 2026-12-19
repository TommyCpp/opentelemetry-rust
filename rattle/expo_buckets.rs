// Rattle port of the bucket kernel from
//   opentelemetry-sdk/src/metrics/internal/exponential_histogram.rs
//
// SKETCH ONLY: the Rattle compiler has never checked this file. The contract
// syntax (`requires` / `ensures` / `#[total]` / `forall`) follows the shape in
// rattle's README; spec-helper names (`spec fn`, `old(..)`, `invariant`) are
// my best guess and will need adjusting against rattle/docs.
//
// Scope: only the pure, single-threaded part, i.e. bin math + bucket array.
// The Mutex / ValueMap / temporality layers stay in Rust.

// ---------------------------------------------------------------------------
// Domain bounds (these are proof facts, not magic numbers)
// ---------------------------------------------------------------------------

pub const EXPO_MAX_SCALE: i8 = 20;
pub const EXPO_MIN_SCALE: i8 = -10;

// For |v| in [min subnormal, f64::MAX] at scale 20 (measured in Rust):
//   get_bin(5e-324) = -1_126_170_625
//   get_bin(MAX)    =  1_073_741_823
// Each one fits in i32, but their DIFFERENCE does not (2.2e9 > i32::MAX).
// That is exactly the bug the original `scale_change` has.
pub const MIN_BIN: i32 = -1_126_170_625;
pub const MAX_BIN: i32 = 1_073_741_823;

spec fn bin_ok(b: i32) -> bool { MIN_BIN <= b && b <= MAX_BIN }

// ---------------------------------------------------------------------------
// Spec model: a bucket array is a function bin -> count
// ---------------------------------------------------------------------------

pub struct ExpoBuckets {
    start_bin: i32,
    counts: Vec<u64>,
}

spec fn end_bin(b: &ExpoBuckets) -> i64 {
    b.start_bin as i64 + b.counts.len() as i64 - 1
}

spec fn wf(b: &ExpoBuckets) -> bool {
    b.counts.len() <= (MAX_BIN as i64 - MIN_BIN as i64 + 1) as usize
        && (b.counts.len() == 0 || (bin_ok(b.start_bin) && end_bin(b) <= MAX_BIN as i64))
}

/// Abstract view: how many samples landed in `bin`.
spec fn count_at(b: &ExpoBuckets, bin: i64) -> u64 {
    if bin < b.start_bin as i64 || bin > end_bin(b) { 0 }
    else { b.counts[(bin - b.start_bin as i64) as usize] }
}

spec fn total(b: &ExpoBuckets) -> u128 { sum(b.counts) }

/// What the index range would be after shifting down by `d` (downscaling by d).
spec fn fits(max_size: i32, low: i64, high: i64, d: u32) -> bool {
    (high >> d) - (low >> d) < max_size as i64
}

// ---------------------------------------------------------------------------
// scale_change: fixed version. The arithmetic is i64, so no overflow is possible.
// ---------------------------------------------------------------------------

#[total]
pub fn scale_change(max_size: i32, bin: i32, start_bin: i32, length: i32) -> u32
    requires max_size >= 1
    requires bin_ok(bin)
    requires length == 0 || (bin_ok(start_bin) && bin_ok(start_bin + length - 1))
    ensures  length == 0 ==> result == 0
    ensures  length > 0 ==> {
        let low  = min(bin, start_bin) as i64;
        let high = max(bin, start_bin + length - 1) as i64;
        // (1) sound: after shifting by `result`, everything fits
        fits(max_size, low, high, result)
        // (2) minimal: one less would not fit
        && (result == 0 || !fits(max_size, low, high, result - 1))
    }
    // (3) bounded: the caller can always tell when scale would underflow
    ensures  result <= 32
{
    if length == 0 {
        return 0;
    }
    // Original code: `if start_bin >= bin { low = bin; high = start_bin+len-1 }`
    // else `{ low = start_bin; high = bin }`. When start_bin < bin < end it
    // uses high = bin, not end. That gives the right answer only because of
    // an unstated invariant (the existing range already fits). With min/max
    // the contract does not depend on that invariant.
    let mut low: i64 = min(bin, start_bin) as i64;
    let mut high: i64 = max(bin, start_bin + length - 1) as i64;

    let mut count: u32 = 0;
    while high - low >= max_size as i64
        invariant low == (min(bin, start_bin) as i64) >> count
        invariant high == (max(bin, start_bin + length - 1) as i64) >> count
        invariant count <= 32
        invariant forall |d: u32| d < count ==> !fits(max_size, low0, high0, d)
        decreases high - low
    {
        low >>= 1;
        high >>= 1;
        count += 1;
    }
    count
}

// ---------------------------------------------------------------------------
// record: add one sample to `bin`, growing the array when needed
// ---------------------------------------------------------------------------

impl ExpoBuckets {
    #[total]
    pub fn record(&mut self, bin: i32)
        requires wf(self)
        requires bin_ok(bin)
        // the caller (ExpoHistogramDataPoint::record) has already downscaled:
        requires self.counts.len() == 0
              || (max(bin as i64, end_bin(self)) - min(bin as i64, self.start_bin as i64))
                 < i32::MAX as i64
        ensures  wf(self)
        ensures  count_at(self, bin as i64) == count_at(old(self), bin as i64) + 1
        ensures  forall |b: i64| b != bin as i64 ==> count_at(self, b) == count_at(old(self), b)
        ensures  total(self) == total(old(self)) + 1
    {
        if self.counts.len() == 0 {
            self.counts = vec![1];
            self.start_bin = bin;
            return;
        }
        let start = self.start_bin as i64;
        let end = end_bin(self);
        let b = bin as i64;

        if b >= start && b <= end {
            // Proof obligation: the index is in bounds. It follows from the
            // branch condition, so no runtime check is generated.
            self.counts[(b - start) as usize] += 1;
        } else if b < start {
            let shift = (start - b) as usize;
            let mut grown = vec![0u64; (end - b + 1) as usize];
            grown[shift..].copy_from_slice(&self.counts);
            grown[0] = 1;
            self.counts = grown;
            self.start_bin = bin;
        } else {
            self.counts.resize((b - start + 1) as usize, 0);
            self.counts[(b - start) as usize] = 1;
        }
    }

    // -----------------------------------------------------------------------
    // downscale: merge every 2^delta adjacent buckets IN PLACE.
    // This is the most interesting proof: it reads and writes the same Vec.
    // -----------------------------------------------------------------------

    #[total]
    pub fn downscale(&mut self, delta: u32)
        requires wf(self)
        requires delta <= 31
        ensures  wf(self)
        ensures  self.start_bin == old(self).start_bin >> delta
        ensures  total(self) == total(old(self))
        // Main theorem: the new bucket j holds exactly the old buckets b
        // with b >> delta == j.
        ensures  forall |j: i64|
                   count_at(self, j)
                   == sum_over(|b: i64| b >> delta == j, |b| count_at(old(self), b))
    {
        if self.counts.len() <= 1 || delta == 0 {
            self.start_bin >>= delta;
            return;
        }
        let steps: usize = 1usize << delta;
        let offset: usize = (self.start_bin as i64).rem_euclid(steps as i64) as usize;

        let mut i: usize = 1;
        while i < self.counts.len()
            // KEY INVARIANT: the write slot never passes the read cursor:
            //   (i + offset) / steps <= i
            // It holds because offset < steps and i >= 1. If it failed, we
            // would overwrite an old count that has not been read yet.
            invariant 1 <= i && i <= self.counts.len()
            invariant offset < steps
            invariant forall |k: usize| k < i ==> (k + offset) / steps <= k
            // prefix [0, (i-1+offset)/steps] already holds merged sums of old[0..i)
            invariant merged_prefix_ok(self.counts, old(self).counts, i, offset, steps)
            // suffix [i, len) is still untouched
            invariant forall |k: usize| i <= k && k < self.counts.len()
                        ==> self.counts[k] == old(self).counts[k]
            decreases self.counts.len() - i
        {
            let idx = i + offset;
            if idx % steps == 0 {
                // the first contributor to a new slot (slot > 0) overwrites it
                self.counts[idx / steps] = self.counts[i];
            } else {
                self.counts[idx / steps] += self.counts[i];
            }
            i += 1;
        }
        let last = (self.counts.len() - 1 + offset) / steps;
        self.counts.truncate(last + 1); // the original allocates a new Vec via .to_vec()
        self.start_bin >>= delta;
    }
}

// ---------------------------------------------------------------------------
// get_bin: the floating-point boundary is the one place where the
// verification goes soft.
// ---------------------------------------------------------------------------

#[total]
pub fn get_bin(scale: i8, v: f64) -> i32
    requires EXPO_MIN_SCALE <= scale && scale <= EXPO_MAX_SCALE
    requires v > 0.0 && v.is_finite()
    ensures  bin_ok(result)                                  // provable
    ensures  scale <= 0 ==> exact_bucket(scale, v, result)   // provable: integer-only path
    ensures  scale > 0  ==> abs(result - ideal_bin(scale, v)) <= 1
    // ^ For scale > 0 the code uses `ln(frac) * LOG2_E * 2^scale`. Proving the
    //   exact OTel bucket (base^i < v <= base^(i+1)) would need a proved libm
    //   `ln` plus error analysis. Two realistic choices:
    //   (a) accept this +/-1 spec and say so in the docs (other OTel SDKs
    //       accept the same error), or
    //   (b) follow the OTel spec's "lookup table" method instead of ln, which
    //       is integer-only and can be proved exact.
{
    let (frac, exp) = frexp(v);
    if scale <= 0 {
        let correction = if frac == 0.5 { 2 } else { 1 };
        return (exp - correction) >> (-scale);
    }
    (exp << scale) + (ln(frac) * LOG2_E * pow2(scale)) as i32 - 1
}
