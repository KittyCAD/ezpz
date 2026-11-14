use super::*;
use faer::sparse::{SparseColMat, Triplet};
use proptest::{
    prelude::*,
    test_runner::{Config, RngSeed, TestRunner},
};
use std::{fmt::Write, str::FromStr};

mod reference;

enum CompareAnalysis {
    Compared,
    NoConstraints,
}

impl crate::Analysis for CompareAnalysis {
    fn analyze(model: Model<'_>) -> Result<Self, NonLinearSystemError> {
        assert_equivalent(SparseColMatRef::new(
            model.jacobian_cache.sym.as_ref(),
            &model.jacobian_cache.vals,
        ));
        Ok(Self::Compared)
    }

    fn no_constraints() -> Self {
        Self::NoConstraints
    }
}

fn assert_equivalent(jacobian: SparseColMatRef<'_, usize, f64>) {
    match (
        component_analysis(jacobian),
        reference::whole_matrix_analysis(jacobian),
    ) {
        (Ok(actual), Ok(expected)) => {
            assert_eq!(actual.underconstrained(), expected.underconstrained());
            assert_eq!(actual.is_underconstrained(), expected.is_underconstrained());
        }
        (Err(actual), Err(expected)) => assert_eq!(actual.to_string(), expected.to_string()),
        (actual, expected) => panic!("analysis mismatch: {actual:?} versus {expected:?}"),
    }
}

#[test]
fn all_fixture_systems_match_whole_matrix() -> Result<(), Box<dyn std::error::Error>> {
    for entry in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../test_cases"))? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() || entry.file_name() == "massive_parallel_system" {
            continue;
        }
        for file in std::fs::read_dir(entry.path())? {
            let path = file?.path();
            if path.extension().is_some_and(|ext| ext == "md") {
                let text = std::fs::read_to_string(&path)?;
                let problem = crate::textual::Problem::from_str(&text)?;
                let result = problem
                    .to_constraint_system()?
                    .solve_no_metadata_inner::<CompareAnalysis>(crate::Config::default())
                    .expect("solve fixture with equivalence assertion");
                assert!(matches!(result.analysis, CompareAnalysis::Compared));
            }
        }
    }
    Ok(())
}

#[test]
fn benchmark_systems_match_whole_matrix() -> Result<(), Box<dyn std::error::Error>> {
    // The remaining benchmark systems use the fixtures covered above.
    let rectangles = include_str!("../../../../test_cases/two_rectangles/problem.md")
        .replace("point p4\n", "")
        .replace("p4 = (2, 2)\n", "")
        .replace("p4 roughly (2,2)\n", "")
        .replace("p4", "p2");
    let mut systems = vec![rectangles];
    for (lines, connected) in [(40, false), (40, true)] {
        let mut text = String::with_capacity(lines * 150);
        writeln!(text, "# constraints")?;
        let points = if connected { lines + 1 } else { lines * 2 };
        for i in 0..points {
            writeln!(text, "point p{i}")?;
        }
        for i in 0..lines {
            if connected {
                writeln!(text, "distance(p{i}, p{}, {})", i + 1, 2.0_f64.sqrt())?;
            } else {
                let a = 2 * i;
                let b = a + 1;
                writeln!(text, "vertical(p{a}, p{b})\np{a}.x={i}\np{a}.y=0\np{b}.y=4")?;
            }
        }
        writeln!(text, "\n# guesses")?;
        for i in 0..points {
            writeln!(
                text,
                "p{i} roughly ({i},{})",
                if connected { i % 2 } else { i }
            )?;
        }
        systems.push(text);
    }
    for text in systems {
        let result = crate::textual::Problem::from_str(&text)?
            .to_constraint_system()?
            .solve_no_metadata_inner::<CompareAnalysis>(crate::Config::default())
            .expect("solve benchmark with equivalence assertion");
        assert!(matches!(result.analysis, CompareAnalysis::Compared));
    }
    Ok(())
}

fn assert_empty_system(rows: usize, cols: usize) {
    let jacobian = SparseColMat::<usize, f64>::try_new_from_triplets(rows, cols, &[])
        .expect("valid empty Jacobian");
    assert!(matches!(
        (
            component_analysis(jacobian.as_ref()),
            reference::whole_matrix_analysis(jacobian.as_ref())
        ),
        (
            Err(NonLinearSystemError::EmptySystemNotAllowed),
            Err(NonLinearSystemError::EmptySystemNotAllowed)
        )
    ));
}

#[test]
fn zero_rows_match_whole_matrix() {
    assert_empty_system(0, 4);
}

#[test]
fn zero_columns_match_whole_matrix() {
    assert_empty_system(3, 0);
}

#[test]
fn random_components_match_whole_matrix() {
    let strategy = prop::collection::vec(
        (1usize..9, prop::collection::vec(-8i32..9, 1..65), -4i32..5),
        2..7,
    );
    let mut runner = TestRunner::new(Config {
        cases: 128,
        rng_seed: RngSeed::Fixed(0x455a505a),
        failure_persistence: None,
        ..Config::default()
    });
    runner
        .run(&strategy, |blocks| {
            let nvars = blocks.iter().map(|b| b.0).sum::<usize>() + 2;
            let mut entries = Vec::with_capacity(nvars * 10);
            let (mut row, mut col) = (0, 0);
            for (width, values, exponent) in blocks {
                let scale = libm::pow(10.0, f64::from(exponent));
                let rows = values.len().div_ceil(width);
                for (i, value) in values.iter().enumerate() {
                    entries.push(Triplet::new(
                        row + i / width,
                        col + i % width,
                        f64::from(*value) * scale,
                    ));
                }
                // Redundant and nearly redundant copies of the first row, on both
                // sides of the global rank threshold when component scales differ.
                for (j, value) in values.iter().take(width).enumerate() {
                    let value = f64::from(*value) * scale;
                    entries.push(Triplet::new(row + rows, col + j, value));
                    entries.push(Triplet::new(
                        row + rows + 1,
                        col + j,
                        value + if j == 0 { 1e-8 * scale } else { 0.0 },
                    ));
                }
                row += rows + 2;
                col += width;
            }
            let jacobian =
                SparseColMat::<usize, f64>::try_new_from_triplets(row + 1, nvars, &entries)
                    .expect("valid random Jacobian");
            assert_equivalent(jacobian.as_ref());
            Ok(())
        })
        .expect("component analysis matches fixed-seed whole-matrix reference");
}

#[test]
fn global_thresholds_and_empty_columns_match_whole_matrix() {
    for values in [
        // The weak singleton is below the global rank cutoff, despite full local rank.
        &[(0, 0, 1e8), (1, 1, 0.5)][..],
        // The last nonzero column falls between the local and global participation
        // cutoffs. The empty column sets the global maximum participation to one.
        &[(0, 0, 1.0), (0, 1, -1.0), (1, 1, 1e-3), (1, 2, -1.0)][..],
        &[][..],
    ] {
        let entries: Vec<_> = values
            .iter()
            .map(|&(r, c, v)| Triplet::new(r, c, v))
            .collect();
        let jacobian = SparseColMat::<usize, f64>::try_new_from_triplets(3, 4, &entries)
            .expect("valid threshold Jacobian");
        assert_equivalent(jacobian.as_ref());
    }
}
