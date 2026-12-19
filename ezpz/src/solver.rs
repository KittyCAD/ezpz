use std::{collections::HashSet, sync::Mutex};

use faer::Side;
use faer::sparse::{Pair, SparseColMatRef, SymbolicSparseColMat, linalg::solvers::SymbolicLlt};

use crate::{
    Constraint, ConstraintEntry, NonLinearSystemError, Warning, WarningContent,
    constraints::JacobianVar, id::Id,
};

mod find_dof;
mod newton;

// Roughly. Most constraints will only involve roughly 4 variables.
// May as well round up to the nearest power of 2.
const NONZEROES_PER_ROW: usize = 8;

// Initial value of the Levenberg-Marquardt damping parameter λ. This is adapted
// during the solve (scaled down on accepted steps, up on rejected ones), so it's
// only a starting point. Some texts use lambda^2 as their scaling parameter, but
// it's a magic constant we have to tune either way so who cares.
// Ref: https://people.csail.mit.edu/jsolomon/share/book/numerical_book.pdf, 4.1.3
const DEFAULT_INITIAL_LAMBDA: f64 = 1e-9;

/// Configuration for how to solve a system.
/// ```
/// let config = ezpz::Config::default()
///     .with_max_iterations(200)
///     .with_convergence_tolerance(1e-10);
/// ```
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct Config {
    /// How many iteration rounds before the solver gives up?
    max_iterations: usize,
    /// How close can the residual be to 0 before we declare the system is solved?
    /// Smaller number means more precise solves.
    residual_tolerance: f64,
    /// Stop iterating if the step size becomes negligible (relative infinity norm).
    step_tolerance: f64,
    /// Initial value of the Levenberg-Marquardt damping parameter λ.
    initial_lambda: f64,
}

impl Config {
    /// How many iteration rounds before the solver gives up?
    pub fn with_max_iterations(mut self, value: usize) -> Self {
        self.max_iterations = value;
        self
    }

    /// How close can the residual be to 0 before we declare the system is solved?
    /// Smaller number means more precise solves.
    pub fn with_convergence_tolerance(mut self, value: f64) -> Self {
        self.residual_tolerance = value;
        self
    }

    /// Stop iterating if the step size becomes negligible (relative infinity norm).
    pub fn with_step_tolerance(mut self, value: f64) -> Self {
        self.step_tolerance = value;
        self
    }

    /// Initial value of the Levenberg-Marquardt damping parameter λ.
    pub fn with_initial_lambda(mut self, value: f64) -> Self {
        self.initial_lambda = value;
        self
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_iterations: 35,
            residual_tolerance: 1e-8,
            step_tolerance: 1e-12,
            initial_lambda: DEFAULT_INITIAL_LAMBDA,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Layout {
    /// Equivalent to number of rows in the matrix being solved.
    pub total_num_residuals: usize,
    /// One variable per column of the matrix.
    pub num_variables: usize,
}

impl Layout {
    pub(crate) fn new(all_variables: &[Id], constraints: &[&Constraint], _config: Config) -> Self {
        // We'll have different numbers of rows in the system depending on whether
        // or not regularization is enabled.
        let num_residuals_constraints: usize = constraints.iter().map(|c| c.residual_dim()).sum();

        // Build the full system.
        let num_residuals = num_residuals_constraints;
        let num_rows = num_residuals;
        Self {
            total_num_residuals: num_rows,
            num_variables: all_variables.len(),
            // num_residuals_constraints,
        }
    }

    pub(crate) fn index_of(&self, var: Id) -> usize {
        var as usize
    }

    fn num_rows(&self) -> usize {
        self.total_num_residuals
    }
}

/// A Jacobian cache.
/// Stores the Jacobian so we don't constantly reallocate it.
struct JacobianCache {
    /// The symbolic structure of the matrix (i.e. which cells are non-zero).
    /// This way the matrix's structure is only allocated once, and reused
    /// between different Jacobian calculations.
    sym: SymbolicSparseColMat<usize>,
    /// The values which belong in that symbolic matrix, sorted in column-major order.
    /// Must be column-major because faer expects that.
    vals: Vec<f64>,
    /// Current offset within each sorted column during assembly.
    offsets: Vec<usize>,
}

/// The problem to actually solve.
/// Note that the initial values of each variable are required for Tikhonov regularization.
pub(crate) struct Model<'c> {
    layout: Layout,
    jacobian_cache: JacobianCache,
    constraints: &'c [ConstraintEntry<'c>],
    row0_scratch: Vec<JacobianVar>,
    row1_scratch: Vec<JacobianVar>,
    row2_scratch: Vec<JacobianVar>,
    pub(crate) warnings: Mutex<Vec<Warning>>,
    lambda_i: faer::sparse::SparseColMat<usize, f64>,
    llt_symbolic: SymbolicLlt<usize>,
}

fn validate_variables(
    constraints: &[ConstraintEntry<'_>],
    all_variables: &[Id],
    initial_values: &[f64],
) -> Result<(), NonLinearSystemError> {
    if all_variables.len() != initial_values.len() {
        return Err(NonLinearSystemError::WrongNumberGuesses {
            labels: all_variables.len(),
            guesses: initial_values.len(),
        });
    }
    let mut known_variables = None;
    let mut row0 = Vec::with_capacity(NONZEROES_PER_ROW);
    let mut row1 = Vec::with_capacity(NONZEROES_PER_ROW);
    let mut row2 = Vec::with_capacity(NONZEROES_PER_ROW);
    for constraint in constraints {
        row0.clear();
        row1.clear();
        row2.clear();
        constraint
            .constraint
            .nonzeroes(&mut row0, &mut row1, &mut row2);
        for &v in row0.iter().chain(&row1).chain(&row2) {
            // IDs usually match their positions. Only build a set for lookups
            // that cannot be confirmed directly (sparse or reordered IDs).
            if all_variables.get(v as usize) == Some(&v) {
                continue;
            }
            let known = known_variables
                .get_or_insert_with(|| all_variables.iter().copied().collect::<HashSet<_>>());
            if !known.contains(&v) {
                return Err(NonLinearSystemError::MissingGuess {
                    constraint_id: constraint.id,
                    variable: v,
                });
            }
        }
    }
    Ok(())
}

impl<'c> Model<'c> {
    pub(crate) fn new(
        constraints: &'c [ConstraintEntry<'c>],
        all_variables: Vec<Id>,
        initial_values: Vec<f64>,
        config: Config,
    ) -> Result<Self, NonLinearSystemError> {
        validate_variables(constraints, &all_variables, &initial_values)?;
        /*
        Firstly, find the size of the relevant matrices.
        Each constraint yields 1 or more residual function f.
        Each residual function f is summed to form the overall residual F.
        Each residual function yields a derivative f'.
        The overall Jacobian is a matrix where
            each row is one of the residual functions.
            each column is a variable
            each cell represents the partial derivative of that column's variable,
            in that row's equation.
        Thus the Jacobian has
            num_rows = number of residual functions,
                       which is >= number of constraints
                       (as each constraint yields 1 or more residual functions)
            num_cols = total number of variables
                       which is = total number of "involved primitive IDs"
        */

        let num_cols = all_variables.len();
        let cs: Vec<_> = constraints.iter().map(|c| c.constraint).collect();
        let layout = Layout::new(&all_variables, cs.as_slice(), config);

        // Generate the Jacobian matrix structure.
        // This is the nonzeroes of `J`.
        // It's MxN.
        let mut nonzero_cells_j: Vec<Pair<usize, usize>> =
            Vec::with_capacity(NONZEROES_PER_ROW * layout.total_num_residuals);
        let mut row_num = 0;
        let mut nonzeroes_scratch0 = Vec::with_capacity(NONZEROES_PER_ROW);
        let mut nonzeroes_scratch1 = Vec::with_capacity(NONZEROES_PER_ROW);
        let mut nonzeroes_scratch2 = Vec::with_capacity(NONZEROES_PER_ROW);
        for constraint in constraints {
            nonzeroes_scratch0.clear();
            nonzeroes_scratch1.clear();
            nonzeroes_scratch2.clear();
            constraint.constraint.nonzeroes(
                &mut nonzeroes_scratch0,
                &mut nonzeroes_scratch1,
                &mut nonzeroes_scratch2,
            );

            let rows = [
                &nonzeroes_scratch0,
                &nonzeroes_scratch1,
                &nonzeroes_scratch2,
            ];
            for row in rows.iter().take(constraint.constraint.residual_dim()) {
                let this_row = row_num;
                row_num += 1;
                for var in *row {
                    let col = layout.index_of(*var);
                    nonzero_cells_j.push(Pair { row: this_row, col });
                }
            }
        }

        // Create symbolic structure; this will automatically deduplicate and sort.
        let (sym, _) = SymbolicSparseColMat::try_new_from_indices(
            layout.num_rows(),
            num_cols,
            &nonzero_cells_j,
        )?;

        let jc = JacobianCache {
            offsets: vec![0; num_cols],
            vals: vec![0.0; sym.compute_nnz()], // We have a nonzero count util.
            sym,
        };

        // Precompute the symbolic Cholesky factorization of A = JᵀJ + λI so we can reuse it inside
        // the Newton loop
        let lambda_i = build_lambda_i(layout.num_variables, config.initial_lambda);
        let llt_symbolic = Self::precompute_symbolic_cholesky(&jc.sym, &lambda_i)?;

        // All done.
        Ok(Self {
            warnings: Default::default(),
            layout,
            jacobian_cache: jc,
            constraints,
            row0_scratch: Vec::with_capacity(NONZEROES_PER_ROW),
            row1_scratch: Vec::with_capacity(NONZEROES_PER_ROW),
            row2_scratch: Vec::with_capacity(NONZEROES_PER_ROW),
            lambda_i,
            llt_symbolic,
        })
    }

    /// This is used in the core Newton solving, but it can be calculated entirely from
    /// the symbolic structure of the constraints. So let's do it here, before running
    /// the newton loop, to keep that loop fast.
    fn precompute_symbolic_cholesky(
        jc_sym: &SymbolicSparseColMat<usize>,
        lambda_i: &faer::sparse::SparseColMat<usize, f64>,
    ) -> Result<SymbolicLlt<usize>, NonLinearSystemError> {
        // Any non-zero values will do; we only care about the sparsity pattern of JᵀJ + λI.
        let ones = vec![1.0; jc_sym.compute_nnz()];
        let j = SparseColMatRef::new(jc_sym.as_ref(), &ones);
        let jt = j.transpose().to_col_major()?;
        let jtj = jt * j;
        let a = jtj + lambda_i;
        Ok(SymbolicLlt::try_new(a.symbolic(), Side::Lower)?)
    }
}

fn build_lambda_i(num_variables: usize, lambda: f64) -> faer::sparse::SparseColMat<usize, f64> {
    faer::sparse::SparseColMat::<usize, f64>::try_new_from_triplets(
        num_variables,
        num_variables,
        &(0..num_variables)
            .map(|i| faer::sparse::Triplet::new(i, i, lambda))
            .collect::<Vec<_>>(),
    )
    .unwrap()
}

/// Connect the model to the Newton-Gauss numeric solver.
impl Model<'_> {
    /// Compute the residual F, figuring out how close the problem is to being solved.
    /// `out` is the global residual vector.
    fn residual(&self, current_assignments: &[f64], out: &mut [f64]) {
        // Each row of `out` corresponds to one row of the matrix, i.e. one equation.
        // Each item of `current_assignments` corresponds to one column of the matrix, i.e. one variable.
        let mut row_num = 0;
        let mut residuals0;
        let mut residuals1;
        let mut residuals2;

        // Compute constraint residuals.
        for (i, constraint) in self.constraints.iter().enumerate() {
            let mut degenerate = false;
            residuals0 = 0.0;
            residuals1 = 0.0;
            residuals2 = 0.0;
            constraint.constraint.residual(
                &self.layout,
                current_assignments,
                &mut residuals0,
                &mut residuals1,
                &mut residuals2,
                &mut degenerate,
            );
            if degenerate {
                let mut warnings = self.warnings.lock().unwrap();
                warnings.push(Warning {
                    about_constraint: Some(i),
                    content: WarningContent::Degenerate,
                });
            }
            for row in [&residuals0, &residuals1, &residuals2]
                .iter()
                .take(constraint.constraint.residual_dim())
            {
                let this_row = row_num;
                row_num += 1;
                out[this_row] = constraint.weight * **row;
            }
        }
    }

    /// Update the values of a cached sparse Jacobian.
    fn refresh_jacobian(&mut self, current_assignments: &[f64]) {
        // To enable per-variable partial derivative accumulation (i.e. local to global
        // Jacobian assembly), we need to zero out the Jacobian values first.
        self.jacobian_cache.vals.fill(0.0);

        self.jacobian_cache.offsets.fill(0);

        // Build values by iterating through constraints in the same order as their construction.
        let mut row_num = 0;
        #[cfg(feature = "dbg-jac")]
        let mut dbg_matrix: Vec<Vec<f64>> = vec![];
        for (i, constraint) in self.constraints.iter().enumerate() {
            let mut degenerate = false;
            self.row0_scratch.clear();
            self.row1_scratch.clear();
            self.row2_scratch.clear();
            constraint.constraint.jacobian_rows(
                &self.layout,
                current_assignments,
                &mut self.row0_scratch,
                &mut self.row1_scratch,
                &mut self.row2_scratch,
                &mut degenerate,
            );
            if degenerate {
                let mut warnings = self.warnings.lock().unwrap();
                warnings.push(Warning {
                    about_constraint: Some(i),
                    content: WarningContent::Degenerate,
                });
            }

            // For each variable in this constraint's set of partial derivatives (Jacobian slice).
            for row in [&self.row0_scratch, &self.row1_scratch, &self.row2_scratch]
                .into_iter()
                .take(constraint.constraint.residual_dim())
            {
                let this_row = row_num;
                row_num += 1;
                #[cfg(feature = "dbg-jac")]
                dbg_matrix.push(vec![0.0; self.layout.num_variables]);
                for jacobian_var in row {
                    let weighted_partial = constraint.weight * jacobian_var.partial_derivative;
                    #[cfg(feature = "dbg-jac")]
                    {
                        dbg_matrix.last_mut().unwrap()[jacobian_var.id as usize] +=
                            weighted_partial;
                    }
                    let col = self.layout.index_of(jacobian_var.id);

                    // Rows arrive in order. Stay on a match so repeated partials
                    // for the same cell accumulate, skipping only earlier rows.
                    let cache = &mut self.jacobian_cache;
                    let range = cache.sym.col_range(col);
                    let rows = &cache.sym.row_idx()[range.clone()];
                    let offset = &mut cache.offsets[col];
                    while rows[*offset] < this_row {
                        *offset += 1;
                    }
                    assert_eq!(rows[*offset], this_row);
                    cache.vals[range.start + *offset] += weighted_partial;
                }
            }
        }
        #[cfg(feature = "dbg-jac")]
        assert_eq!(dbg_matrix.len(), self.layout.num_rows());
        #[cfg(feature = "dbg-jac")]
        {
            for (i, dbg_row) in dbg_matrix.into_iter().enumerate() {
                let inner: Vec<_> = dbg_row
                    .into_iter()
                    .map(|d| {
                        if d.is_sign_positive() {
                            format!(" {d:.2}")
                        } else {
                            format!("{d:.2}")
                        }
                    })
                    .collect();
                eprintln!("Row {i}: [{}]", inner.join(" "));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::datatypes::inputs::DatumPoint;

    #[test]
    fn validates_sparse_ids_in_constraint_order() {
        let constraint = Constraint::ScalarEqual(Id::MAX, 17);
        let entries = [ConstraintEntry {
            constraint: &constraint,
            id: 7,
            priority: 0,
            weight: 1.0,
        }];
        validate_variables(&entries, &[17, Id::MAX], &[0.0; 2]).expect("both IDs are present");
        assert!(matches!(
            validate_variables(&entries, &[0], &[]),
            Err(NonLinearSystemError::WrongNumberGuesses {
                labels: 1,
                guesses: 0
            })
        ));
        assert!(matches!(
            validate_variables(&entries, &[0], &[0.0]),
            Err(NonLinearSystemError::MissingGuess {
                constraint_id: 7,
                variable: Id::MAX
            })
        ));
    }

    #[test]
    fn refreshes_tall_column_with_repeated_partials() {
        // The first row aliases both variables, so its two partials cancel.
        let constraints: Vec<_> = (0..512).map(|i| Constraint::ScalarEqual(0, i)).collect();
        let entries: Vec<_> = constraints
            .iter()
            .enumerate()
            .map(|(id, constraint)| ConstraintEntry {
                constraint,
                id,
                priority: 0,
                weight: (id + 1) as f64,
            })
            .collect();
        let values = vec![0.0; constraints.len()];
        let mut model = Model::new(
            &entries,
            (0..512).collect(),
            values.clone(),
            Config::default(),
        )
        .expect("valid hub model");
        let mut expected = vec![0.0];
        expected.extend(entries[1..].iter().map(|entry| entry.weight));
        expected.extend(entries[1..].iter().map(|entry| -entry.weight));

        for _ in 0..2 {
            model.refresh_jacobian(&values);
            let cache = &model.jacobian_cache;
            assert_eq!(
                &cache.sym.row_idx()[cache.sym.col_range(0)],
                &(0..512).collect::<Vec<_>>()
            );
            assert_eq!(cache.vals, expected);
        }
    }

    #[test]
    fn reports_missing_guess_for_second_row_ids() {
        // PointsCoincident puts X ids in row0 and Y ids in row1; omit the Y ids to hit row1 check.
        let constraint =
            Constraint::PointsCoincident(DatumPoint::new_xy(0, 1), DatumPoint::new_xy(2, 3));
        let entry = ConstraintEntry {
            constraint: &constraint,
            id: 42,
            priority: 0,
            weight: 1.0,
        };

        let all_variables = vec![0, 2]; // Only X components, missing Y components.
        let initial_values = vec![0.0, 0.0];

        let Err(err) = Model::new(&[entry], all_variables, initial_values, Config::default())
        else {
            panic!("expected missing guess error");
        };

        match err {
            NonLinearSystemError::MissingGuess {
                constraint_id,
                variable,
            } => {
                assert_eq!(constraint_id, 42);
                assert_eq!(variable, 1); // First missing Y id encountered from row1 branch.
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }
}
