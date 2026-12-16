use crate::allocator::{Allocator, NodePtr};
use crate::chia_dialect::ClvmFlags;
use crate::cost::{Cost, check_cost};
use crate::error::EvalErr;
use crate::op_utils::{atom, uint_atom};
use crate::reduction::{Reduction, Response};

// Placeholder assignment. Its unknown-op charge is constant.
pub(crate) const VERIFY_OPCODE: u32 = 37;
const MIN_COST: Cost = 500;

pub(crate) fn op_verify(
    allocator: &Allocator,
    operator: NodePtr,
    args: NodePtr,
    max_cost: Cost,
    flags: ClvmFlags,
) -> Response {
    let Some((declared_cost, rest)) = allocator.next(args) else {
        return Err(EvalErr::InvalidOpArg(
            args,
            "verify requires a cost and index".into(),
        ));
    };
    let Some((index, _)) = allocator.next(rest) else {
        return Err(EvalErr::InvalidOpArg(
            args,
            "verify requires a cost and index".into(),
        ));
    };
    let declared_cost = uint_atom::<8>(
        allocator,
        declared_cost,
        "verify",
        ClvmFlags::CANONICAL_INTS,
    )?;
    if declared_cost < MIN_COST {
        return Err(EvalErr::CostExceeded);
    }
    check_cost(declared_cost, max_cost)?;

    let index_atom = atom(allocator, index, "verify index")?;
    let magnitude = match index_atom.as_ref() {
        [] => &[][..],
        [0, high, ..] if high & 0x80 != 0 => &index_atom.as_ref()[1..],
        [high, ..] if *high > 0 && high & 0x80 == 0 => index_atom.as_ref(),
        _ => {
            return Err(EvalErr::InvalidOpArg(
                index,
                "verify index requires a canonical nonnegative integer".into(),
            ));
        }
    };
    if magnitude.starts_with(&[0xff, 0xff]) {
        return Err(EvalErr::Reserved(index));
    }

    // Variant activation can enforce exact required cost while preserving this
    // charge for calls that pass the newly enabled check.
    if flags.contains(ClvmFlags::NO_UNKNOWN_OPS) {
        Err(EvalErr::Unimplemented(operator))
    } else {
        Ok(Reduction(declared_cost, allocator.nil()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chia_dialect::ChiaDialect;
    use crate::dialect::{Dialect, OperatorSet};
    use crate::run_program;

    fn list(allocator: &mut Allocator, items: &[NodePtr]) -> NodePtr {
        items.iter().rev().fold(allocator.nil(), |tail, item| {
            allocator.new_pair(*item, tail).unwrap()
        })
    }

    #[test]
    fn verify_activation_cost() {
        let mut allocator = Allocator::new();
        let operator = allocator.new_small_number(VERIFY_OPCODE).unwrap();
        let nil = allocator.nil();
        let quote = allocator.one();
        let index = allocator.new_pair(quote, nil).unwrap();

        for declared in [0_u32, 1, 499, 500, 501] {
            let cost = allocator.new_small_number(declared).unwrap();
            let cost = allocator.new_pair(quote, cost).unwrap();
            let program = list(&mut allocator, &[operator, cost, index]);
            let old =
                run_program(&mut allocator, &ChiaDialect::default(), program, nil, 1000).unwrap();
            let new = run_program(
                &mut allocator,
                &ChiaDialect::new(ClvmFlags::ENABLE_VERIFY),
                program,
                nil,
                1000,
            );
            assert_eq!(old.1, nil);
            if declared < 500 {
                assert_eq!(new, Err(EvalErr::CostExceeded));
            } else {
                // The declared cost replaces the unknown-op charge of 1.
                let total = old.0 - 1 + Cost::from(declared);
                assert_eq!(new, Ok(Reduction(total, nil)));
            }
        }
    }

    #[test]
    fn verify_unknown_variant_and_pre_hard_fork() {
        let mut allocator = Allocator::new();
        let operator = allocator.new_small_number(VERIFY_OPCODE).unwrap();
        let cost = allocator.new_small_number(500).unwrap();
        let wide_index = allocator.new_atom(&[1, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        let args = list(&mut allocator, &[cost, wide_index]);
        let nil = allocator.nil();
        let lenient = ChiaDialect::new(ClvmFlags::ENABLE_VERIFY | ClvmFlags::NEW_COST_MODEL);
        let strict = ChiaDialect::new(ClvmFlags::ENABLE_VERIFY | ClvmFlags::NO_UNKNOWN_OPS);
        assert_eq!(
            lenient.op(&mut allocator, operator, args, 500, OperatorSet::Default),
            Ok(Reduction(500, nil)),
        );
        assert_eq!(
            strict.op(&mut allocator, operator, args, 500, OperatorSet::Default),
            Err(EvalErr::Unimplemented(operator)),
        );
        assert_eq!(
            lenient.op(
                &mut allocator,
                operator,
                args,
                500,
                OperatorSet::PreHardFork
            ),
            Ok(Reduction(1, nil)),
        );
    }

    #[test]
    fn verify_cost_limits() {
        let mut allocator = Allocator::new();
        let operator = allocator.new_small_number(VERIFY_OPCODE).unwrap();
        let nil = allocator.nil();
        let flags = ClvmFlags::ENABLE_VERIFY;
        for declared in [499_u32, 500, 501] {
            let cost = allocator.new_small_number(declared).unwrap();
            let args = list(&mut allocator, &[cost, nil]);
            let declared = Cost::from(declared);
            let expected = if declared < 500 {
                Err(EvalErr::CostExceeded)
            } else {
                Ok(Reduction(declared, nil))
            };
            assert_eq!(
                op_verify(&allocator, operator, args, declared, flags),
                expected
            );
            assert_eq!(
                op_verify(&allocator, operator, args, declared - 1, flags),
                Err(EvalErr::CostExceeded)
            );
        }
        let cost = allocator
            .new_atom(&[0, 255, 255, 255, 255, 255, 255, 255, 255])
            .unwrap();
        let args = list(&mut allocator, &[cost, nil]);
        assert_eq!(
            op_verify(&allocator, operator, args, Cost::MAX, flags),
            Ok(Reduction(Cost::MAX, nil))
        );
    }

    #[test]
    fn verify_malformed_arguments() {
        let mut allocator = Allocator::new();
        let operator = allocator.new_small_number(VERIFY_OPCODE).unwrap();
        let nil = allocator.nil();
        let valid_cost = allocator.new_small_number(500).unwrap();
        let flags = ClvmFlags::ENABLE_VERIFY;
        let pair = allocator.new_pair(nil, nil).unwrap();
        let malformed = [
            allocator.new_atom(&[0]).unwrap(),
            allocator.new_atom(&[0, 1]).unwrap(),
            allocator.new_atom(&[0x80]).unwrap(),
            pair,
        ];
        for node in malformed {
            for items in [[valid_cost, node], [node, nil]] {
                let args = list(&mut allocator, &items);
                assert!(matches!(
                    op_verify(&allocator, operator, args, 500, flags),
                    Err(EvalErr::InvalidOpArg(_, _))
                ));
            }
        }
        let missing_index = list(&mut allocator, &[nil]);
        assert!(matches!(
            op_verify(&allocator, operator, missing_index, 500, flags),
            Err(EvalErr::InvalidOpArg(_, _))
        ));
    }

    #[test]
    fn verify_reserved_index_uses_unsigned_magnitude() {
        let mut allocator = Allocator::new();
        let operator = allocator.new_small_number(VERIFY_OPCODE).unwrap();
        let nil = allocator.nil();
        let cost = allocator.new_small_number(500).unwrap();
        for bytes in [&[0, 0xff, 0xff][..], &[0, 0xff, 0xff, 1][..]] {
            let index = allocator.new_atom(bytes).unwrap();
            let args = list(&mut allocator, &[cost, index]);
            for flags in [
                ClvmFlags::ENABLE_VERIFY,
                ClvmFlags::ENABLE_VERIFY | ClvmFlags::NO_UNKNOWN_OPS,
            ] {
                assert_eq!(
                    op_verify(&allocator, operator, args, 500, flags),
                    Err(EvalErr::Reserved(index))
                );
            }
        }
        let index = allocator.new_atom(&[0, 0xff, 0xfe]).unwrap();
        let args = list(&mut allocator, &[cost, index]);
        assert_eq!(
            op_verify(&allocator, operator, args, 500, ClvmFlags::ENABLE_VERIFY),
            Ok(Reduction(500, nil))
        );
    }
}
