use crate::allocator::{Allocator, NodePtr, NodeVisitor};
use crate::bls_ops::{
    op_bls_g1_multiply, op_bls_g1_negate, op_bls_g1_subtract, op_bls_g2_add, op_bls_g2_multiply,
    op_bls_g2_negate, op_bls_g2_subtract, op_bls_map_to_g1, op_bls_map_to_g2,
    op_bls_pairing_identity, op_bls_verify,
};
use crate::core_ops::{op_cons, op_eq, op_first, op_if, op_listp, op_raise, op_rest};
use crate::cost::Cost;
use crate::dialect::{Dialect, OperatorSet};
use crate::error::EvalErr;
use crate::keccak256_ops::op_keccak256;
use crate::more_ops::{
    op_add, op_all, op_any, op_ash, op_coinid, op_concat, op_div, op_divmod, op_gr, op_gr_bytes,
    op_logand, op_logior, op_lognot, op_logxor, op_lsh, op_mod, op_modpow, op_multiply, op_not,
    op_point_add, op_pubkey_for_exp, op_sha256, op_strlen, op_substr, op_subtract, op_unknown,
};
use crate::reduction::Response;
use crate::secp_ops::{
    op_secp256k1_verify, op_secp256r1_verify, op_secp384r1_verify, op_secp521r1_verify,
};
use crate::sha_tree_op::op_sha256_tree;
use bitflags::bitflags;

bitflags! {
    /// Type-safe CLVM dialect flags. Use for combining and checking flags only.
    #[repr(transparent)]
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct ClvmFlags: u32 {
        /// require integers passed to operators use canonical representation,
        /// meaning no unnecessary leading zeros
        const CANONICAL_INTS = 0x0001;

        /// Unknown operators are disallowed (otherwise they are no-ops with
        /// well defined cost).
        const NO_UNKNOWN_OPS = 0x0002;

        /// When set, limits the number of atom-bytes allowed to be allocated,
        /// as well as the number of pairs.
        const LIMIT_HEAP = 0x0004;

        /// Make bls_g1_negate and bls_g2_negate accept invalid points, as long
        /// as they at least have the right number of bytes in the atoms.
        /// Hard-fork; enable only when it activates.
        const RELAXED_BLS = 0x0008;

        /// some limits for mempool mode
        const LIMIT_SOFTFORK = 0x0010;

        /// When set, operators that return nil/one may be treated as GC
        /// candidates (allocator checkpoint/restore). When not set,
        /// gc_candidate() always returns false.
        const ENABLE_GC = 0x0020;

        /// some limits for mempool mode
        const LIMITS = 0x0040;

        /// Enables secp384r1_verify (66) and secp521r1_verify (67).
        /// These one-byte opcodes require hard-fork activation.
        const ENABLE_SECP384_SECP521_LOW_OPS = 0x0080;

        /// Enables the keccak256 op *outside* the softfork guard. Hard-fork;
        /// enable only when it activates.
        const ENABLE_KECCAK_OPS_OUTSIDE_GUARD = 0x0100;

        const DISABLE_OP = 0x200;

        /// Enables the sha256tree op *outside* the softfork guard. Hard-fork;
        /// enable only when it activates.
        const ENABLE_SHA256_TREE = 0x0400;

        /// Enables secp opcodes 64 (secp256k1_verify) and 65 (secp256r1_verify).
        const ENABLE_SECP_OPS = 0x0800;

        /// Use malachite-bigint instead of num-bigint for div, divmod, mod, and modpow.
        const MALACHITE = 0x1000;

        /// Use the revised cost model for operators (if, listp, sha256,
        /// add, subtract, multiply, div, divmod, mod, gr, substr, logand,
        /// logior, logxor, coinid, g1_multiply, g2_multiply, g1_map,
        /// g2_map, bls_pairing_identity, bls_verify, modpow, keccak256,
        /// sha256tree, softfork). Off by default.
        const NEW_COST_MODEL = 0x2000;

        /// Preserve atom, pair, and heap byte accounting when exiting a softfork guard.
        const SOFTFORK_ACCOUNTING = 0x4000;

        /// Enables secp384r1_verify (0x89543f01) and secp521r1_verify
        /// (0x89543f00). Soft-fork; enable only when it activates.
        const ENABLE_SECP384_SECP521_OPS = 0x8000;
    }
}

/// The default mode when running generators in mempool-mode (i.e. the stricter
/// mode).
///
/// `LIMITS` is deliberately excluded: callers OR flags onto `MEMPOOL_MODE` and
/// can't remove a baked-in flag, so `LIMITS` is set explicitly only when
/// enforcing pre-hard-fork operand size limits.
pub const MEMPOOL_MODE: ClvmFlags = ClvmFlags::NO_UNKNOWN_OPS
    .union(ClvmFlags::LIMIT_HEAP)
    .union(ClvmFlags::DISABLE_OP)
    .union(ClvmFlags::CANONICAL_INTS)
    .union(ClvmFlags::LIMIT_SOFTFORK);

fn unknown_operator(
    allocator: &mut Allocator,
    o: NodePtr,
    args: NodePtr,
    flags: ClvmFlags,
    max_cost: Cost,
) -> Response {
    if flags.contains(ClvmFlags::NO_UNKNOWN_OPS) {
        Err(EvalErr::Unimplemented(o))?
    } else {
        op_unknown(allocator, o, args, max_cost, flags)
    }
}

pub struct ChiaDialect {
    flags: ClvmFlags,
}

impl ChiaDialect {
    pub fn new(mut flags: ClvmFlags) -> ChiaDialect {
        // The caller is responsible for setting LIMITS and NEW_COST_MODEL as
        // mutually exclusive flags. This normalization is purely defensive.
        if flags.contains(ClvmFlags::NEW_COST_MODEL) {
            flags.remove(ClvmFlags::LIMITS);
        }
        ChiaDialect { flags }
    }
}

impl Default for ChiaDialect {
    fn default() -> Self {
        ChiaDialect {
            flags: ClvmFlags::empty(),
        }
    }
}

impl Dialect for ChiaDialect {
    // determine whether the specified operator is a candidate for garbage
    // collection, meaning we save the state of the Allocator and potentially
    // restore it once the operator returns
    fn gc_candidate(&self, allocator: &Allocator, op: NodePtr) -> bool {
        if !self.flags.contains(ClvmFlags::ENABLE_GC) {
            return false;
        }
        // apply listp eq gr_bytes sha256 strlen add subtract multiply
        // div divmod gr ash lsh logand logior logxor lognot point_add
        // pubkey_for_exp not any all coinid bls_g1_subtract
        // bls_g1_multiply bls_g1_negate bls_g2_add bls_g2_subtract
        // bls_g2_multiply bls_g2_negate bls_map_to_g1
        // bls_pairing_identity bls_verify modpow mod keccak256
        // sha256_tree
        #[allow(clippy::match_like_matches_macro)]
        match allocator.node(op) {
            NodeVisitor::U32(
                2 | 7 | 9 | 10 | 11 | 13 | 16 | 17 | 18 | 19 | 20 | 21 | 22 | 23 | 24 | 25 | 26
                | 27 | 29 | 30 | 32 | 33 | 34 | 48 | 49 | 50 | 51 | 56 | 58 | 59 | 60 | 61 | 62
                | 63,
            ) => true,
            _ => false,
        }
    }

    fn op(
        &self,
        allocator: &mut Allocator,
        o: NodePtr,
        argument_list: NodePtr,
        max_cost: Cost,
        extension: OperatorSet,
    ) -> Response {
        let flags = self.flags
            | match extension {
                // This is the default set of operators, so no special flags need to be added.
                OperatorSet::Default => ClvmFlags::empty(),

                // Since BLS has been hardforked in universally, this has no effect.
                OperatorSet::Bls => ClvmFlags::empty(),

                // Keccak is allowed as if it were a default operator, inside of the softfork guard.
                OperatorSet::Keccak => ClvmFlags::ENABLE_KECCAK_OPS_OUTSIDE_GUARD,

                // Everything introduced before the hard fork is available in
                // the cost-exempt mode.
                OperatorSet::PreHardFork => ClvmFlags::ENABLE_KECCAK_OPS_OUTSIDE_GUARD,
            };

        let op_len = allocator.atom_len(o);
        if op_len == 4 {
            // these are unknown operators with assigned cost
            // the formula is:
            // +---+---+---+------------+
            // | multiplier|XX | XXXXXX |
            // +---+---+---+---+--------+
            //  ^           ^    ^
            //  |           |    + 6 bits ignored when computing cost
            // cost         |
            // (3 bytes)    + 2 bits
            //                cost_function

            let b = allocator.atom(o);
            let opcode = u32::from_be_bytes(b.as_ref().try_into().unwrap());

            // the secp operators have a fixed cost of 1850000 and 1300000,
            // which makes the multiplier 0x1c3a8f and 0x0cf84f (there is an
            // implied +1) and cost function 0
            // secp384r1_verify and secp521r1_verify both cost 9000000; the last byte
            // tells them apart and keeps cost function 0
            let f = match opcode {
                0x13d61f00 => op_secp256k1_verify,
                0x1c3a8f00 => op_secp256r1_verify,
                0x89543f01 if flags.contains(ClvmFlags::ENABLE_SECP384_SECP521_OPS) => {
                    op_secp384r1_verify
                }
                0x89543f00 if flags.contains(ClvmFlags::ENABLE_SECP384_SECP521_OPS) => {
                    op_secp521r1_verify
                }
                _ => {
                    return unknown_operator(allocator, o, argument_list, flags, max_cost);
                }
            };
            return f(allocator, argument_list, max_cost, flags);
        }
        if op_len != 1 {
            return unknown_operator(allocator, o, argument_list, flags, max_cost);
        }
        let Some(op) = allocator.small_number(o) else {
            return unknown_operator(allocator, o, argument_list, flags, max_cost);
        };
        let f = match op {
            // 1 = quote
            // 2 = apply
            3 => op_if,
            4 => op_cons,
            5 => op_first,
            6 => op_rest,
            7 => op_listp,
            8 => op_raise,
            9 => op_eq,
            10 => op_gr_bytes,
            11 => op_sha256,
            12 => op_substr,
            13 => op_strlen,
            14 => op_concat,
            // 15 ---
            16 => op_add,
            17 => op_subtract,
            18 => op_multiply,
            19 => op_div,
            20 => op_divmod,
            21 => op_gr,
            22 => op_ash,
            23 => op_lsh,
            24 => op_logand,
            25 => op_logior,
            26 => op_logxor,
            27 => op_lognot,
            // 28 ---
            29 => op_point_add,
            30 => op_pubkey_for_exp,
            // 31 ---
            32 => op_not,
            33 => op_any,
            34 => op_all,
            // 35 ---
            // 36 = softfork
            48 => op_coinid,
            49 => op_bls_g1_subtract,
            50 => op_bls_g1_multiply,
            51 => op_bls_g1_negate,
            52 => op_bls_g2_add,
            53 => op_bls_g2_subtract,
            54 => op_bls_g2_multiply,
            55 => op_bls_g2_negate,
            56 => op_bls_map_to_g1,
            57 => op_bls_map_to_g2,
            58 => op_bls_pairing_identity,
            59 => op_bls_verify,
            60 => {
                // DISABLE_OP disables modpow, unless the cost model bounds it.
                if flags.contains(ClvmFlags::DISABLE_OP)
                    && !flags.contains(ClvmFlags::NEW_COST_MODEL)
                {
                    return Err(EvalErr::Unimplemented(o))?;
                }
                op_modpow
            }
            61 => op_mod,
            62 if flags.contains(ClvmFlags::ENABLE_KECCAK_OPS_OUTSIDE_GUARD) => op_keccak256,
            63 if flags.contains(ClvmFlags::ENABLE_SHA256_TREE) => op_sha256_tree,
            64 if flags.contains(ClvmFlags::ENABLE_SECP_OPS) => op_secp256k1_verify,
            65 if flags.contains(ClvmFlags::ENABLE_SECP_OPS) => op_secp256r1_verify,
            66 if flags.contains(ClvmFlags::ENABLE_SECP384_SECP521_LOW_OPS) => op_secp384r1_verify,
            67 if flags.contains(ClvmFlags::ENABLE_SECP384_SECP521_LOW_OPS) => op_secp521r1_verify,
            _ => {
                return unknown_operator(allocator, o, argument_list, flags, max_cost);
            }
        };
        f(allocator, argument_list, max_cost, flags)
    }

    fn quote_kw(&self) -> u32 {
        1
    }
    fn apply_kw(&self) -> u32 {
        2
    }
    fn softfork_kw(&self) -> u32 {
        36
    }

    // interpret the extension argument passed to the softfork operator, and
    // return the Operators it enables (or None) if we don't know what it means
    fn softfork_extension(&self, ext: u32) -> OperatorSet {
        if self.flags.contains(ClvmFlags::NEW_COST_MODEL) {
            // Both ext-0 (BLS) and ext-1 (keccak) become PreHardFork, which
            // broadens ext-0 to also allow keccak256. This is fine because the
            // new cost model is itself a hard fork, activated at the same height.
            match ext {
                0 | 1 => OperatorSet::PreHardFork,
                _ => OperatorSet::Default,
            }
        } else {
            match ext {
                // Extension 0 is for the BLS operators, and is still valid.
                // However, the extension doesn't add any addition opcodes,
                // because the BLS operators were hardforked into the main set.
                0 => OperatorSet::Bls,

                // Extension 1 is for the keccak256 operator.
                1 => OperatorSet::Keccak,

                // Extensions 2 and beyond are considered invalid by the mempool.
                // However, all future extensions are valid in consensus mode and reserved for future softforks.
                _ => OperatorSet::Default,
            }
        }
    }

    fn allow_unknown_ops(&self) -> bool {
        !self.flags.contains(ClvmFlags::NO_UNKNOWN_OPS)
    }

    fn flags(&self) -> ClvmFlags {
        self.flags
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitflags::Flags;

    #[test]
    fn no_overlapping_flags() {
        for (i, a) in ClvmFlags::FLAGS.iter().enumerate() {
            for b in &ClvmFlags::FLAGS[i + 1..] {
                assert_eq!(
                    a.value().bits() & b.value().bits(),
                    0,
                    "flags {} and {} overlap",
                    a.name(),
                    b.name()
                );
            }
        }
    }

    #[test]
    fn mempool_mode_excludes_limits() {
        assert!(!MEMPOOL_MODE.contains(ClvmFlags::LIMITS));
    }

    #[test]
    fn new_cost_model_clears_limits() {
        // NEW_COST_MODEL drops LIMITS; the two are mutually exclusive.
        let dialect = ChiaDialect::new(ClvmFlags::NEW_COST_MODEL | ClvmFlags::LIMITS);
        assert!(dialect.flags().contains(ClvmFlags::NEW_COST_MODEL));
        assert!(!dialect.flags().contains(ClvmFlags::LIMITS));

        let dialect = ChiaDialect::new(ClvmFlags::LIMITS);
        assert!(dialect.flags().contains(ClvmFlags::LIMITS));
    }
}
