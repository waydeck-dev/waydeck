use std::sync::OnceLock;

use thiserror::Error;

use crate::MAX_FEC_TOTAL_SHARDS;

#[derive(Debug, Error)]
pub enum FecError {
    #[error("invalid FEC geometry: k={k}, m={m} (require k>=1 and k+m<={MAX_FEC_TOTAL_SHARDS})")]
    InvalidGeometry { k: usize, m: usize },

    #[error("not enough shards to recover: have {available}, need {required}")]
    InsufficientShards { available: usize, required: usize },

    #[error("shard length mismatch: expected {expected}, got {actual}")]
    ShardLengthMismatch { expected: usize, actual: usize },

    #[error("singular FEC matrix during inversion (corrupt shard indices)")]
    SingularMatrix,
}

struct Gf256Tables {
    exp: [u8; 512],
    log: [u8; 256],
}

fn gf_tables() -> &'static Gf256Tables {
    static TABLES: OnceLock<Gf256Tables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut exp = [0u8; 512];
        let mut log = [0u8; 256];
        let mut x: u16 = 1;
        for (i, slot) in exp.iter_mut().enumerate().take(255) {
            *slot = x as u8;
            log[x as usize] = i as u8;
            x <<= 1;
            if (x & 0x100) != 0 {
                x ^= 0x11d; // x^8 + x^4 + x^3 + x^2 + 1
            }
        }
        for i in 255..512 {
            exp[i] = exp[i - 255];
        }
        Gf256Tables { exp, log }
    })
}

#[inline]
fn gf_mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        return 0;
    }
    let t = gf_tables();
    t.exp[t.log[a as usize] as usize + t.log[b as usize] as usize]
}

#[inline]
fn gf_inv(a: u8) -> u8 {
    debug_assert!(a != 0);
    let t = gf_tables();
    t.exp[255 - t.log[a as usize] as usize]
}

#[inline]
fn gf_div(a: u8, b: u8) -> u8 {
    debug_assert!(b != 0);
    if a == 0 {
        return 0;
    }
    let t = gf_tables();
    t.exp[t.log[a as usize] as usize + 255 - t.log[b as usize] as usize]
}

/// Normalized Cauchy coding coefficient for parity row `r` (0..m) and data column `c` (0..k).
///
/// Defined as `M[r, c] = (x_0 ^ y_c) / (x_r ^ y_c)` with `x_r = k + r`, `y_c = c`.
/// Properties:
/// 1. For `r == 0`, `M[0, c] == 1` for all `c`, so parity shard 0 is a pure XOR fast-path.
/// 2. Scaling columns of a Cauchy matrix by non-zero scalars `(x_0 ^ y_c)` preserves MDS:
///    every `k x k` submatrix of `[I_k ; M]` is guaranteed invertible over GF(2^8).
#[inline]
fn parity_coeff(k: usize, r: usize, c: usize) -> u8 {
    if r == 0 {
        return 1;
    }
    let x0 = k as u8;
    let xr = (k + r) as u8;
    let yc = c as u8;
    gf_div(x0 ^ yc, xr ^ yc)
}

#[inline]
fn gf_mul_add_slice(dst: &mut [u8], src: &[u8], coeff: u8) {
    if coeff == 0 {
        return;
    }
    if coeff == 1 {
        for (d, &s) in dst.iter_mut().zip(src.iter()) {
            *d ^= s;
        }
        return;
    }
    let t = gf_tables();
    let log_c = t.log[coeff as usize] as usize;
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        if s != 0 {
            *d ^= t.exp[log_c + t.log[s as usize] as usize];
        }
    }
}

/// Encode `m` systematic FEC parity shards from `k` equal-length data shards.
///
/// Every data shard MUST have the exact same byte length `shard_len`.
/// Returns `m` parity shards of length `shard_len`.
pub fn encode_fec_shards(data_shards: &[&[u8]], m: usize) -> Result<Vec<Vec<u8>>, FecError> {
    let k = data_shards.len();
    if k == 0 || k + m > MAX_FEC_TOTAL_SHARDS {
        return Err(FecError::InvalidGeometry { k, m });
    }
    if m == 0 {
        return Ok(Vec::new());
    }
    let shard_len = data_shards[0].len();
    for s in data_shards.iter().skip(1) {
        if s.len() != shard_len {
            return Err(FecError::ShardLengthMismatch {
                expected: shard_len,
                actual: s.len(),
            });
        }
    }

    let mut parity = vec![vec![0u8; shard_len]; m];
    for (r, p_shard) in parity.iter_mut().enumerate() {
        for (c, d_shard) in data_shards.iter().enumerate() {
            let coeff = parity_coeff(k, r, c);
            gf_mul_add_slice(p_shard, d_shard, coeff);
        }
    }
    Ok(parity)
}

/// Reconstruct all `k` missing data shards in-place using any `k` present shards out of `k + m`.
///
/// `shards` has length `k + m`: indices `0..k` are data shards, `k..k+m` are parity shards.
/// All `Some` entries must have identical length `shard_len`.
/// On success, indices `0..k` are all guaranteed `Some(Vec<u8>)`.
pub fn reconstruct_data_shards(
    shards: &mut [Option<Vec<u8>>],
    k: usize,
    m: usize,
) -> Result<(), FecError> {
    if k == 0 || k + m > MAX_FEC_TOTAL_SHARDS || shards.len() != k + m {
        return Err(FecError::InvalidGeometry { k, m });
    }

    let missing_data: Vec<usize> = (0..k).filter(|&i| shards[i].is_none()).collect();
    if missing_data.is_empty() {
        return Ok(());
    }

    let shard_len = shards
        .iter()
        .flatten()
        .next()
        .ok_or(FecError::InsufficientShards {
            available: 0,
            required: k,
        })?
        .len();

    for s in shards.iter().flatten() {
        if s.len() != shard_len {
            return Err(FecError::ShardLengthMismatch {
                expected: shard_len,
                actual: s.len(),
            });
        }
    }

    // Fast path: exactly 1 missing data shard and parity shard 0 (pure XOR) is present!
    if missing_data.len() == 1 && m >= 1 && shards[k].is_some() {
        let missing_idx = missing_data[0];
        let mut recovered = shards[k].as_ref().unwrap().clone();
        for (c, slot) in shards.iter().enumerate().take(k) {
            if c != missing_idx {
                let src = slot.as_ref().unwrap();
                for (d, &s) in recovered.iter_mut().zip(src.iter()) {
                    *d ^= s;
                }
            }
        }
        shards[missing_idx] = Some(recovered);
        return Ok(());
    }

    // Collect `k` available shard indices (preferring present data shards + needed parity shards).
    let mut present_indices = Vec::with_capacity(k);
    for (idx, slot) in shards.iter().enumerate() {
        if slot.is_some() {
            present_indices.push(idx);
            if present_indices.len() == k {
                break;
            }
        }
    }
    if present_indices.len() < k {
        return Err(FecError::InsufficientShards {
            available: present_indices.len(),
            required: k,
        });
    }

    // Build `k x k` encoding submatrix for the chosen `present_indices` and invert via Gauss-Jordan.
    // We only need to solve the `p x p` system for the `p = missing_data.len()` missing data shards!
    let p = missing_data.len();
    let parity_used: Vec<usize> = present_indices
        .iter()
        .copied()
        .filter(|&idx| idx >= k)
        .collect();
    debug_assert_eq!(parity_used.len(), p);

    // Subtract known data shards from each used parity shard:
    // rhs[i] = parity[r_i] ^ sum_{c present} M[r_i, c] * data[c]
    // Then sum_{j in 0..p} M[r_i, missing[j]] * data[missing[j]] = rhs[i]
    let mut rhs = Vec::with_capacity(p);
    for &p_idx in &parity_used {
        let r = p_idx - k;
        let mut acc = shards[p_idx].as_ref().unwrap().clone();
        for (c, slot) in shards.iter().enumerate().take(k) {
            if let Some(d_shard) = slot.as_ref() {
                let coeff = parity_coeff(k, r, c);
                gf_mul_add_slice(&mut acc, d_shard, coeff);
            }
        }
        rhs.push(acc);
    }

    // Build `p x p` matrix A where A[i][j] = M[r_i, missing[j]] and solve A * X = rhs in-place.
    let mut a = vec![vec![0u8; p]; p];
    for (i, &p_idx) in parity_used.iter().enumerate() {
        let r = p_idx - k;
        for (j, &m_col) in missing_data.iter().enumerate() {
            a[i][j] = parity_coeff(k, r, m_col);
        }
    }

    // Gauss-Jordan elimination over GF(2^8) directly transforming `rhs` into the solution!
    for col in 0..p {
        let pivot_row = (col..p)
            .find(|&row| a[row][col] != 0)
            .ok_or(FecError::SingularMatrix)?;

        if pivot_row != col {
            a.swap(col, pivot_row);
            rhs.swap(col, pivot_row);
        }

        let pivot = a[col][col];
        if pivot != 1 {
            let inv = gf_inv(pivot);
            for cell in &mut a[col][col..p] {
                *cell = gf_mul(*cell, inv);
            }
            for byte in &mut rhs[col] {
                *byte = gf_mul(*byte, inv);
            }
        }

        for row in 0..p {
            if row == col {
                continue;
            }
            let factor = a[row][col];
            if factor == 0 {
                continue;
            }
            for j in col..p {
                a[row][j] ^= gf_mul(factor, a[col][j]);
            }
            // Split borrow `rhs` cleanly
            let (src_row, dst_row) = if row < col {
                let (head, tail) = rhs.split_at_mut(col);
                (&tail[0], &mut head[row])
            } else {
                let (head, tail) = rhs.split_at_mut(row);
                (&head[col], &mut tail[0])
            };
            gf_mul_add_slice(dst_row, src_row, factor);
        }
    }

    for (missing_idx, recovered) in missing_data.into_iter().zip(rhs) {
        shards[missing_idx] = Some(recovered);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_data(k: usize, len: usize) -> Vec<Vec<u8>> {
        (0..k)
            .map(|i| {
                (0..len)
                    .map(|j| ((i * 37 + j * 13 + (i ^ j)) & 0xFF) as u8)
                    .collect()
            })
            .collect()
    }

    #[test]
    fn xor_single_loss_recovery() {
        let orig = make_test_data(12, 1300);
        let refs: Vec<&[u8]> = orig.iter().map(|v| v.as_slice()).collect();
        let parity = encode_fec_shards(&refs, 1).unwrap();
        assert_eq!(parity.len(), 1);

        for drop_idx in 0..orig.len() {
            let mut shards: Vec<Option<Vec<u8>>> = orig.iter().cloned().map(Some).collect();
            shards.push(Some(parity[0].clone()));
            shards[drop_idx] = None;
            reconstruct_data_shards(&mut shards, orig.len(), 1).unwrap();
            assert_eq!(shards[drop_idx].as_ref().unwrap(), &orig[drop_idx]);
        }
    }

    #[test]
    fn multi_loss_burst_and_scattered_recovery() {
        let k = 24;
        let m = 5;
        let orig = make_test_data(k, 1024);
        let refs: Vec<&[u8]> = orig.iter().map(|v| v.as_slice()).collect();
        let parity = encode_fec_shards(&refs, m).unwrap();

        // Case 1: Burst loss of 5 consecutive data shards
        let mut shards: Vec<Option<Vec<u8>>> = orig.iter().cloned().map(Some).collect();
        shards.extend(parity.iter().cloned().map(Some));
        for slot in shards.iter_mut().take(12).skip(7) {
            *slot = None;
        }
        reconstruct_data_shards(&mut shards, k, m).unwrap();
        for i in 0..k {
            assert_eq!(shards[i].as_ref().unwrap(), &orig[i], "mismatch at shard {i}");
        }

        // Case 2: Mixed loss of 3 data shards and 2 parity shards (including parity 0!)
        let mut shards: Vec<Option<Vec<u8>>> = orig.iter().cloned().map(Some).collect();
        shards.extend(parity.iter().cloned().map(Some));
        shards[0] = None;
        shards[11] = None;
        shards[23] = None;
        shards[k] = None; // drop XOR parity 0
        shards[k + 3] = None;
        reconstruct_data_shards(&mut shards, k, m).unwrap();
        for i in 0..k {
            assert_eq!(shards[i].as_ref().unwrap(), &orig[i], "mismatch at shard {i}");
        }

        // Case 3: Too many lost -> InsufficientShards
        let mut shards: Vec<Option<Vec<u8>>> = orig.iter().cloned().map(Some).collect();
        shards.extend(parity.iter().cloned().map(Some));
        for slot in shards.iter_mut().take(m + 1) {
            *slot = None;
        }
        assert!(matches!(
            reconstruct_data_shards(&mut shards, k, m),
            Err(FecError::InsufficientShards { .. })
        ));
    }

    #[test]
    fn single_data_shard_with_fec() {
        let orig = make_test_data(1, 512);
        let refs: Vec<&[u8]> = orig.iter().map(|v| v.as_slice()).collect();
        let parity = encode_fec_shards(&refs, 2).unwrap();
        let mut shards = vec![None, Some(parity[0].clone()), Some(parity[1].clone())];
        reconstruct_data_shards(&mut shards, 1, 2).unwrap();
        assert_eq!(shards[0].as_ref().unwrap(), &orig[0]);
    }
}
