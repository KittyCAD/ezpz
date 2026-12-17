//! Finding degrees of freedom and assessing which variables are underconstrained.
use faer::{
    Mat,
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
        debug_assert_eq!(
            self.layout.num_variables,
            j_sparse.ncols(),
            "Jacobian was malformed, Adam messed something up here."
        );
        component_analysis(j_sparse)
    }
}

fn root(parents: &mut [usize], mut col: usize) -> usize {
    while parents[col] != col {
        parents[col] = parents[parents[col]];
        col = parents[col];
    }
    col
}

fn component_analysis(
    j_sparse: SparseColMatRef<'_, usize, f64>,
) -> Result<FreedomAnalysis, NonLinearSystemError> {
    let nvars = j_sparse.ncols();
    let mut parents: Vec<_> = (0..nvars).collect();
    let mut row_owner = vec![usize::MAX; j_sparse.nrows()];
    for col in 0..nvars {
        for row in j_sparse.row_idx_of_col(col) {
            let owner = &mut row_owner[row];
            if *owner == usize::MAX {
                *owner = col;
            } else {
                let a = root(&mut parents, *owner);
                let b = root(&mut parents, col);
                parents[a.max(b)] = a.min(b);
            }
        }
    }
    for col in 0..nvars {
        parents[col] = root(&mut parents, col);
    }
    // Preserve the existing dense path for a single component and empty systems.
    if nvars == 0 || j_sparse.nrows() == 0 || parents.iter().all(|&p| p == parents[0]) {
        drop(parents);
        drop(row_owner);
        let j_dense = j_sparse.to_dense();
        let qr = ColPivQr::new(j_dense.as_mat_ref());
        let tolerance = TOLERANCE_BASE * largest_qr_diagonal(&qr)?;
        let nullspace = orthonormal_nullspace(qr, nvars, tolerance)?;
        let underconstrained = underconstrained_variables(nullspace.as_mat_ref(), nvars);
        return Ok(FreedomAnalysis::new(underconstrained));
    }

    let mut columns: Vec<_> = (0..nvars).map(|_| Vec::with_capacity(0)).collect();
    for col in 0..nvars {
        columns[parents[col]].push(col);
    }
    let mut row_counts = vec![0; nvars];
    for owner in &mut row_owner {
        if *owner != usize::MAX {
            let count = &mut row_counts[parents[*owner]];
            *owner = *count;
            *count += 1;
        }
    }
    let mut factors = Vec::with_capacity(nvars);
    let mut largest_diagonal = 0.0;
    let mut participation = vec![1.0; nvars];
    for (component, cols) in columns.iter().enumerate().filter(|(_, c)| !c.is_empty()) {
        if row_counts[component] == 0 {
            continue; // A zero column participates fully in the nullspace.
        }
        let mut block = Mat::zeros(row_counts[component], cols.len());
        for (local_col, &col) in cols.iter().enumerate() {
            for (row, value) in j_sparse.row_idx_of_col(col).zip(j_sparse.val_of_col(col)) {
                block[(row_owner[row], local_col)] = *value;
            }
        }
        let qr = ColPivQr::new(block.as_mat_ref());
        largest_diagonal = libm::fmax(largest_diagonal, largest_qr_diagonal(&qr)?);
        factors.push((component, qr));
    }
    // Orthogonal blocks share the whole matrix's largest QR diagonal and rank cutoff.
    let tolerance = TOLERANCE_BASE * largest_diagonal;
    for (component, qr) in factors {
        let cols = &columns[component];
        let nullspace = orthonormal_nullspace(qr, cols.len(), tolerance)?;
        for (&col, row) in cols.iter().zip(nullspace.row_iter()) {
            participation[col] = row.squared_norm_l2();
        }
    }
    let mut underconstrained = Vec::with_capacity(nvars);
    classify_participation(&participation, &mut underconstrained);
    Ok(FreedomAnalysis::new(underconstrained))
}

fn largest_qr_diagonal(qr: &ColPivQr<f64>) -> Result<f64, NonLinearSystemError> {
    let r = qr.R();
    let ndiag = r.nrows().min(r.ncols());
    (0..ndiag)
        .map(|i| r.get(i, i).abs())
        .reduce(libm::fmax)
        .ok_or(NonLinearSystemError::EmptySystemNotAllowed)
}

fn orthonormal_nullspace(
    qr: ColPivQr<f64>,
    nvars: usize,
    tolerance: f64,
) -> Result<Mat<f64>, NonLinearSystemError> {
    let r = qr.R();
    let ndiag = r.nrows().min(r.ncols());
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
    let mut underconstrained = Vec::with_capacity(nvars);
    classify_participation(&participation, &mut underconstrained);
    underconstrained
}

fn classify_participation(participation: &[f64], underconstrained: &mut Vec<crate::Id>) {
    let max_participation = participation.iter().copied().fold(0.0, libm::fmax);
    // Relative threshold to classify variables
    let var_tol = 1e-3 * max_participation;
    let squared_tol = var_tol * var_tol;

    underconstrained.extend(
        (0..participation.len())
            .filter(|&j| participation[j] > squared_tol)
            .map(|x| x as u32),
    );
}

#[cfg(test)]
mod tests;
