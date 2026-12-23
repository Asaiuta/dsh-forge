//! Shannon entropy estimation and packing/encryption classification for binary sections.

/// Cap direct byte scanning at 4 MiB per section; larger sections are sampled
/// uniformly across 64 evenly spaced 64 KiB windows so analysis stays fast on
/// multi-megabyte binaries.
pub const MAX_ENTROPY_SAMPLE_BYTES: usize = 4 * 1024 * 1024;
const SAMPLE_WINDOW_BYTES: usize = 64 * 1024;
const SAMPLE_WINDOWS: usize = MAX_ENTROPY_SAMPLE_BYTES / SAMPLE_WINDOW_BYTES;

/// Compute Shannon entropy in bits per byte (`0.0..=8.0`).
pub fn shannon_entropy(data: &[u8]) -> f64 {
    if data.is_empty() {
        return 0.0;
    }

    let mut counts = [0u64; 256];
    let mut total = 0u64;

    if data.len() <= MAX_ENTROPY_SAMPLE_BYTES {
        for &b in data {
            counts[b as usize] += 1;
        }
        total = data.len() as u64;
    } else {
        let max_start = data.len().saturating_sub(SAMPLE_WINDOW_BYTES);
        let denom = SAMPLE_WINDOWS.saturating_sub(1).max(1);
        for i in 0..SAMPLE_WINDOWS {
            // Use u128 to prevent overflow when computing proportional window offset.
            let start = ((max_start as u128) * (i as u128) / (denom as u128)) as usize;
            let end = start.saturating_add(SAMPLE_WINDOW_BYTES).min(data.len());
            if let Some(slice) = data.get(start..end) {
                for &b in slice {
                    counts[b as usize] += 1;
                }
                total = total.saturating_add(slice.len() as u64);
            }
        }
    }

    if total == 0 {
        return 0.0;
    }

    let total_f = total as f64;
    let mut entropy = 0.0_f64;
    for &count in &counts {
        if count > 0 {
            let p = (count as f64) / total_f;
            entropy -= p * p.log2();
        }
    }

    if !entropy.is_finite() {
        0.0
    } else {
        entropy.clamp(0.0, 8.0)
    }
}

/// Round entropy to 2 decimal places while staying in `0.0..=8.0`.
pub fn round_entropy(entropy: f64) -> f64 {
    if !entropy.is_finite() {
        return 0.0;
    }
    let clamped = entropy.clamp(0.0, 8.0);
    let rounded = (clamped * 100.0).round() / 100.0;
    if rounded == 0.0 {
        0.0 // avoid -0.0
    } else {
        rounded.clamp(0.0, 8.0)
    }
}

/// Classify a section's Shannon entropy:
/// - `< 6.5`: `"normal"`
/// - `6.5..=7.2`: `"compressed_or_dense"`
/// - `> 7.2`: `"high_entropy_packed_or_encrypted"`
pub fn classify_entropy(entropy: f64) -> &'static str {
    if !entropy.is_finite() || entropy < 6.5 {
        "normal"
    } else if entropy <= 7.2 {
        "compressed_or_dense"
    } else {
        "high_entropy_packed_or_encrypted"
    }
}

/// Compute rounded entropy and its matching classification label.
pub fn analyze_section_entropy(data: &[u8]) -> (f64, &'static str) {
    let value = round_entropy(shannon_entropy(data));
    (value, classify_entropy(value))
}
