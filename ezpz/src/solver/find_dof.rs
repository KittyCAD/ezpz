//! Finding degrees of freedom and assessing which variables are underconstrained.
use faer::{
    Mat, MatRef,
    linalg::solvers::{ColPivQr, Qr},
    mat::{AsMatMut, AsMatRef},
    perm::permute_rows,
    sparse::SparseColMatRef,
};

use crate::{FreedomAnalysis, NonLinearSystemError, solver::Model};

const TOLERANCE_BASE: f64 = 1E-8;

impl Model<'_> {
    pub(crate) fn freedom_analysis(&self) -> Result<FreedomAnalysis, NonLinearSystemError> {
        let j_sparse =
            SparseColMatRef::new(self.jacobian_cache.sym.as_ref(), &self.jacobian_cache.vals);
        let nvars = self.layout.num_variables;
        debug_assert_eq!(
            nvars,
            j_sparse.ncols(),
            "Jacobian was malformed, Adam messed something up here."
        );

        if certifies_full_rank(j_sparse) {
            return Ok(FreedomAnalysis::default());
        }

        let j_dense = j_sparse.to_dense();
        let nullspace = orthonormal_nullspace(j_dense.as_mat_ref(), nvars)?;
        let underconstrained = underconstrained_variables(nullspace.as_mat_ref(), nvars);
        Ok(FreedomAnalysis::new(underconstrained))
    }
}

/// Try to prove all QR pivots clear the existing relative tolerance, in any
/// column order. Failure to prove this says nothing about the actual rank.
///
/// With one unknown in row i, the triangle inequality gives
/// `|x_j| <= B_j ||Jx||_inf`, `B_j = (1 + sum_{k != j} |J_ik| B_k) / |J_ij|`.
/// Round each positive operation up. If all columns get bounds, any combination
/// with `||x||_inf >= 1` has `||Jx||_2 >= 1/max(B)`. This includes subtracting
/// any combination of preceding columns from a pivot column.
fn certifies_full_rank(j: SparseColMatRef<'_, usize, f64>) -> bool {
    let (m, n) = (j.nrows(), j.ncols());
    if n == 0 || m < n {
        return false;
    }

    #[derive(Clone, Copy)]
    struct Row {
        remaining: usize,
        column: usize,
        entry: usize,
        numerator: f64,
    }

    let mut rows = vec![
        Row {
            remaining: 0,
            column: 0,
            entry: 0,
            numerator: 1.0,
        };
        m
    ];
    let sym = j.symbolic();
    let values = j.val();
    let mut scale = 0.0_f64;
    for col in 0..n {
        let mut norm = 0.0;
        for idx in sym.col_range(col) {
            let a = values[idx].abs();
            if a == 0.0 {
                continue;
            }
            // Leave tiny, nonfinite and extreme inputs to QR. Keep ample
            // headroom for squaring column norms in the factorization.
            if !(TOLERANCE_BASE..=1e100).contains(&a) {
                return false;
            }
            norm = (norm + a).next_up();
            let row = &mut rows[sym.row_idx()[idx]];
            row.remaining += 1;
            // XOR cancels each eliminated entry, leaving the singleton's
            // column and value index without building a row-major copy.
            row.column ^= col;
            row.entry ^= idx;
        }
        if norm == 0.0 {
            return false;
        }
        scale = scale.max(norm);
    }

    // The largest column 1-norm bounds every exact QR diagonal. Budget
    // 128*m*n*eps times this scale per column for Householder backward
    // error (n reflectors with length-m dot products). For ||x||_inf = 1
    // all n column errors can add. Double that allowance and require 16x
    // the rank cutoff as well, well away from rounding at the boundary.
    let error = 128.0 * f64::EPSILON * m as f64 * n as f64;
    let margin = scale * (16.0 * TOLERANCE_BASE + 2.0 * n as f64 * error);
    let mut ready = Vec::with_capacity(m);
    for (i, row) in rows.iter().enumerate() {
        if row.remaining == 1 {
            ready.push(i);
        }
    }

    let mut certified = 0;
    while let Some(i) = ready.pop() {
        let pivot = rows[i];
        if pivot.remaining == 0 {
            // Another row already certified this column.
            continue;
        }
        let bound = (pivot.numerator / values[pivot.entry].abs()).next_up();
        if !bound.is_finite() || bound * margin >= 1.0 {
            return false;
        }
        certified += 1;
        for idx in sym.col_range(pivot.column) {
            let a = values[idx].abs();
            if a == 0.0 {
                continue;
            }
            let row = &mut rows[sym.row_idx()[idx]];
            row.remaining -= 1;
            row.column ^= pivot.column;
            row.entry ^= idx;
            row.numerator = (row.numerator + (a * bound).next_up()).next_up();
            if row.remaining == 1 {
                ready.push(sym.row_idx()[idx]);
            }
        }
    }
    certified == n
}

fn orthonormal_nullspace(
    jacobian: MatRef<'_, f64>,
    nvars: usize,
) -> Result<Mat<f64>, NonLinearSystemError> {
    let qr = ColPivQr::new(jacobian);
    let r = qr.R();
    let ndiag = r.nrows().min(r.ncols());

    let largest_diagonal = (0..ndiag)
        .map(|i| r.get(i, i).abs())
        .reduce(libm::fmax)
        .ok_or(NonLinearSystemError::EmptySystemNotAllowed)?;
    let tolerance = TOLERANCE_BASE * largest_diagonal;
    let rank = (0..ndiag)
        .take_while(|&i| r.get(i, i).abs() > tolerance)
        .count();
    let nullity = nvars - rank;

    let mut permuted_nullspace = Mat::zeros(nvars, nullity);
    for free_col in 0..nullity {
        let free_var = rank + free_col;
        permuted_nullspace[(free_var, free_col)] = 1.0;

        // For J P^T = Q R, solve R11 x + R12 z = 0 with one free
        // coordinate of z set to 1. This gives a basis for null(J P^T).
        for i in (0..rank).rev() {
            let mut rhs = *r.get(i, free_var);
            for j in (i + 1)..rank {
                rhs += r.get(i, j) * permuted_nullspace[(j, free_col)];
            }

            let diagonal = r.get(i, i);
            if diagonal.abs() <= tolerance {
                return Err(NonLinearSystemError::EmptySystemNotAllowed);
            }
            permuted_nullspace[(i, free_col)] = -rhs / diagonal;
        }
    }

    let mut nullspace = Mat::zeros(nvars, nullity);
    permute_rows(
        nullspace.as_mat_mut(),
        permuted_nullspace.as_mat_ref(),
        qr.P().inverse(),
    );

    Ok(Qr::new(nullspace.as_mat_ref()).compute_thin_Q())
}

fn underconstrained_variables(
    nullspace: faer::mat::generic::Mat<faer::mat::Ref<'_, f64>>,
    nvars: usize,
) -> Vec<crate::Id> {
    debug_assert_eq!(nvars, nullspace.nrows());

    // Compute participation norm for each variable.
    // If a variable's participation is basically zero, then it's constrained.
    // If it's nonzero, then it moves in some DOF and is unconstrained.
    let participation: Vec<f64> = nullspace
        .row_iter()
        .map(|row| row.squared_norm_l2())
        .collect();
    let max_participation = participation.iter().copied().fold(0.0, libm::fmax);

    // Relative threshold to classify variables
    let var_tol = 1e-3 * max_participation;
    let squared_tol = var_tol * var_tol;

    (0..nvars)
        .filter(|&j| participation[j] > squared_tol)
        .map(|x| x as u32)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use faer::sparse::{SparseColMat, Triplet};

    fn check<const M: usize, const N: usize>(matrix: [[f64; N]; M], expected: bool) {
        // Keep explicit zeros, as in the symbolic Jacobian cache.
        let entries: Vec<_> = matrix
            .into_iter()
            .enumerate()
            .flat_map(|(i, row)| {
                row.into_iter()
                    .enumerate()
                    .map(move |(j, a)| Triplet::new(i, j, a))
            })
            .collect();
        let j = SparseColMat::try_new_from_triplets(M, N, &entries).expect("valid matrix");
        assert_eq!(certifies_full_rank(j.as_ref()), expected);
        if expected {
            let q = orthonormal_nullspace(j.to_dense().as_mat_ref(), N).expect("nonempty");
            assert_eq!(q.ncols(), 0);
        }
    }

    #[test]
    fn propagates_bounds_through_permuted_and_redundant_rows() {
        check(
            [
                [0.0, 2.0, -2.0],
                [1.0, 0.0, 0.0],
                [3.0, -3.0, 0.0],
                [-2.0, 0.0, 0.0],
            ],
            true,
        );
    }

    #[test]
    fn incomplete_proof_defers_to_qr() {
        check::<0, 0>([], false);
        check([[1.0, -1.0]], false);
        check([[1.0, 0.0], [2.0, 0.0]], false);
        check([[1.0, -1.0], [1.0, 1.0]], false);
        check([[1.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 1.0]], false);
    }

    #[test]
    fn questionable_coefficients_defer_to_qr() {
        for a in [1e-10, 1e-8, 2e-8, 1e200, f64::INFINITY, f64::NAN] {
            check([[1.0, 0.0], [-1.0, a]], false);
        }
    }

    #[test]
    fn small_local_errors_can_amplify_along_the_chain() {
        check([[1.0, 0.0, 0.0], [1.0, 1e-4, 0.0], [0.0, 1.0, 1e-4]], false);
    }
}
