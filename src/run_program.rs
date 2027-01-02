use super::traverse_path::traverse_path;
#[cfg(not(feature = "no-fastpath"))]
use super::traverse_path::traverse_path_fast;
#[cfg(not(feature = "no-fastpath"))]
use crate::allocator::NodeVisitor;
use crate::allocator::{Allocator, Checkpoint, MaybeRestore, NodePtr, SExp, TransparentCheckpoint};
use crate::chia_dialect::ClvmFlags;
use crate::cost::Cost;
use crate::dialect::{Dialect, OperatorSet};
use crate::error::{EvalErr, Result};
use crate::op_utils::{first, get_args, uint_atom};
use crate::reduction::{Reduction, Response};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How often (in CLVM cost units) to check whether the wall-clock timeout has
/// been exceeded. Checking the clock on every operator would be too expensive.
const TIMEOUT_CHECK_INTERVAL: Cost = 1_000_000;

// lowered from 46
const QUOTE_COST: Cost = 20;
// lowered from 138
const APPLY_COST: Cost = 90;
// the cost of entering a softfork guard
const GUARD_COST: Cost = 140;
const NEW_GUARD_COST: Cost = 500;
// mandatory base cost for every operator we execute
const OP_COST: Cost = 1;

// The max number of elements allowed on the stack. The program fails if this is
// exceeded
const STACK_SIZE_LIMIT: usize = 20000000;

#[cfg(feature = "pre-eval")]
pub type PreEval = Box<dyn Fn(&mut Allocator, NodePtr, NodePtr) -> Result<Option<Box<PostEval>>>>;

#[cfg(feature = "pre-eval")]
pub type PostEval = dyn Fn(&mut Allocator, Option<NodePtr>);

#[repr(u8)]
enum Operation {
    Apply,
    Cons,
    ExitGuard,
    SwapEval,
    RestoreAllocator,
    PopDiagnosticFrame(Option<RetainedEvalFrame>),

    #[cfg(feature = "pre-eval")]
    PostEval,
}

/// A raw CLVM evaluation frame active when evaluation failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvalFrame {
    /// The program being evaluated.
    pub program: NodePtr,
    /// The environment the program is evaluated in.
    pub environment: NodePtr,
}

/// An evaluation error together with the active evaluation frames.
#[derive(Debug, PartialEq)]
pub struct EvalFailure {
    /// The original evaluator error.
    pub error: EvalErr,
    /// Retained active frames, ordered from oldest to newest.
    pub frames: Vec<EvalFrame>,
    /// The number of older active frames omitted from `frames`.
    pub truncated: usize,
}

/// The result of an evaluator run with failure diagnostics enabled.
pub type DiagnosticResponse = std::result::Result<Reduction, EvalFailure>;

#[derive(Clone, Copy)]
struct RetainedEvalFrame {
    frame: EvalFrame,
    depth: usize,
}

struct DiagnosticState {
    frames: VecDeque<RetainedEvalFrame>,
    active_depth: usize,
    max_frames: usize,
}

impl DiagnosticState {
    fn new(max_frames: usize) -> Self {
        Self {
            frames: VecDeque::new(),
            active_depth: 0,
            max_frames,
        }
    }

    fn push(&mut self, program: NodePtr, environment: NodePtr) -> Option<RetainedEvalFrame> {
        self.active_depth += 1;
        if self.max_frames == 0 {
            return None;
        }
        let evicted = (self.frames.len() == self.max_frames)
            .then(|| self.frames.pop_front().expect("non-empty retained frames"));
        self.frames.push_back(RetainedEvalFrame {
            frame: EvalFrame {
                program,
                environment,
            },
            depth: self.active_depth,
        });
        evicted
    }

    fn pop(&mut self, evicted: Option<RetainedEvalFrame>) {
        debug_assert!(self.active_depth > 0);
        if self.frames.back().map(|frame| frame.depth) == Some(self.active_depth) {
            self.frames.pop_back();
        }
        self.active_depth -= 1;
        if let Some(frame) = evicted {
            self.frames.push_front(frame);
        }
    }

    fn failure(self, error: EvalErr) -> EvalFailure {
        EvalFailure {
            error,
            truncated: self.active_depth - self.frames.len(),
            frames: self.frames.into_iter().map(|frame| frame.frame).collect(),
        }
    }
}

trait FrameTracker {
    fn push(&mut self, program: NodePtr, environment: NodePtr)
    -> (bool, Option<RetainedEvalFrame>);
    fn pop(&mut self, evicted: Option<RetainedEvalFrame>);
}

impl FrameTracker for () {
    #[inline(always)]
    fn push(
        &mut self,
        _program: NodePtr,
        _environment: NodePtr,
    ) -> (bool, Option<RetainedEvalFrame>) {
        (false, None)
    }

    #[inline(always)]
    fn pop(&mut self, _evicted: Option<RetainedEvalFrame>) {}
}

impl FrameTracker for DiagnosticState {
    fn push(
        &mut self,
        program: NodePtr,
        environment: NodePtr,
    ) -> (bool, Option<RetainedEvalFrame>) {
        (true, self.push(program, environment))
    }

    fn pop(&mut self, evicted: Option<RetainedEvalFrame>) {
        self.pop(evicted);
    }
}

#[cfg(feature = "counters")]
#[derive(Debug)]
pub struct Counters {
    pub val_stack_usage: usize,
    pub env_stack_usage: usize,
    pub op_stack_usage: usize,
    pub atom_count: u32,
    pub allocated_atom_count: u32,
    pub pair_count: u32,
    pub allocated_pair_count: u32,
    pub heap_size: u32,
    pub max_atom_count: u32,
    pub max_pair_count: u32,
    pub max_heap_size: u32,
}

#[cfg(feature = "counters")]
impl Counters {
    fn new() -> Self {
        Counters {
            val_stack_usage: 0,
            env_stack_usage: 0,
            op_stack_usage: 0,
            atom_count: 0,
            allocated_atom_count: 0,
            pair_count: 0,
            allocated_pair_count: 0,
            heap_size: 0,
            max_atom_count: 0,
            max_pair_count: 0,
            max_heap_size: 0,
        }
    }
}

// this represents the state we were in before entering a soft-fork guard. We
// may need this to long-jump out of the guard, and also to validate the cost
// when exiting the guard
struct SoftforkGuard {
    // This is the expected cost of the program when exiting the guard. i.e. the
    // current_cost + the first argument to the operator
    expected_cost: Cost,

    // When exiting a softfork guard, all values used inside it are zapped. This
    // was the state of the allocator before entering. We restore to this state
    // on exit.
    allocator_state: Checkpoint,

    // this specifies which new operators are available
    operator_set: OperatorSet,

    #[cfg(test)]
    start_cost: Cost,
}

impl SoftforkGuard {
    fn cost_exempt(&self) -> bool {
        // puzzles prior to the 3.0 hard fork that used the softfork operator
        // for OperatorSet 0 (BLS) or 1 (KECCAK) will have specified the cost
        // based on the pre-hardfork cost model. They are grandfathered-in by
        // ignoring the specified cost, and just apply the new cost model to the
        // puzzle instead.
        matches!(self.operator_set, OperatorSet::PreHardFork)
    }
}

// `run_program` has three stacks:
// 1. the operand stack of `NodePtr` objects. val_stack
// 2. the operator stack of Operation. op_stack
// 3. the environment stack (points to the environment for the current
//    operation). env_stack

struct RunProgramContext<'a, D, F = ()> {
    allocator: &'a mut Allocator,
    dialect: &'a D,
    val_stack: Vec<NodePtr>,
    env_stack: Vec<NodePtr>,
    op_stack: Vec<Operation>,
    softfork_stack: Vec<SoftforkGuard>,
    allocator_stack: Vec<TransparentCheckpoint>,
    /// When set, execution fails with [`EvalErr::Timeout`] once wall-clock
    /// time exceeds this duration (checked every [`TIMEOUT_CHECK_INTERVAL`]
    /// cost units via a monotonic clock).
    timeout: Option<Duration>,
    diagnostics: F,
    #[cfg(feature = "counters")]
    pub counters: Counters,

    #[cfg(feature = "pre-eval")]
    pre_eval: Option<PreEval>,
    #[cfg(feature = "pre-eval")]
    posteval_stack: Vec<Box<PostEval>>,
}

impl<'a, D: Dialect, F: FrameTracker> RunProgramContext<'a, D, F> {
    #[cfg(feature = "counters")]
    #[inline(always)]
    fn account_val_push(&mut self) {
        self.counters.val_stack_usage =
            std::cmp::max(self.counters.val_stack_usage, self.val_stack.len());
    }

    #[cfg(feature = "counters")]
    #[inline(always)]
    fn account_env_push(&mut self) {
        self.counters.env_stack_usage =
            std::cmp::max(self.counters.env_stack_usage, self.env_stack.len());
    }

    #[cfg(feature = "counters")]
    #[inline(always)]
    fn account_op_push(&mut self) {
        self.counters.op_stack_usage =
            std::cmp::max(self.counters.op_stack_usage, self.op_stack.len());
    }

    #[cfg(not(feature = "counters"))]
    #[inline(always)]
    fn account_val_push(&mut self) {}

    #[cfg(not(feature = "counters"))]
    #[inline(always)]
    fn account_env_push(&mut self) {}

    #[cfg(not(feature = "counters"))]
    #[inline(always)]
    fn account_op_push(&mut self) {}

    pub fn pop(&mut self) -> Result<NodePtr> {
        let v: Option<NodePtr> = self.val_stack.pop();
        match v {
            None => Err(EvalErr::InternalError(
                NodePtr::NIL,
                "value stack empty".to_string(),
            ))?,
            Some(k) => Ok(k),
        }
    }
    pub fn push(&mut self, node: NodePtr) -> Result<()> {
        if self.val_stack.len() == STACK_SIZE_LIMIT {
            return Err(EvalErr::ValueStackLimitReached(node));
        }
        self.val_stack.push(node);
        self.account_val_push();
        Ok(())
    }

    pub fn push_env(&mut self, env: NodePtr) -> Result<()> {
        if self.env_stack.len() == STACK_SIZE_LIMIT {
            return Err(EvalErr::EnvironmentStackLimitReached(env));
        }
        self.env_stack.push(env);
        self.account_env_push();
        Ok(())
    }
}

impl<'a, D: Dialect> RunProgramContext<'a, D> {
    #[cfg(feature = "pre-eval")]
    fn new_with_pre_eval(
        allocator: &'a mut Allocator,
        dialect: &'a D,
        pre_eval: Option<PreEval>,
    ) -> Self {
        RunProgramContext {
            allocator,
            dialect,
            val_stack: Vec::new(),
            env_stack: Vec::new(),
            op_stack: Vec::new(),
            softfork_stack: Vec::new(),
            allocator_stack: Vec::new(),
            timeout: None,
            diagnostics: (),
            #[cfg(feature = "counters")]
            counters: Counters::new(),
            pre_eval,
            posteval_stack: Vec::new(),
        }
    }

    fn new(allocator: &'a mut Allocator, dialect: &'a D) -> Self {
        RunProgramContext {
            allocator,
            dialect,
            val_stack: Vec::new(),
            env_stack: Vec::new(),
            op_stack: Vec::new(),
            softfork_stack: Vec::new(),
            allocator_stack: Vec::new(),
            timeout: None,
            diagnostics: (),
            #[cfg(feature = "counters")]
            counters: Counters::new(),
            #[cfg(feature = "pre-eval")]
            pre_eval: None,
            #[cfg(feature = "pre-eval")]
            posteval_stack: Vec::new(),
        }
    }

    fn new_with_timeout(allocator: &'a mut Allocator, dialect: &'a D, timeout: Duration) -> Self {
        let mut rpc = Self::new(allocator, dialect);
        rpc.timeout = Some(timeout);
        rpc
    }
}

impl<'a, D: Dialect, F: FrameTracker> RunProgramContext<'a, D, F> {
    fn cons_op(&mut self) -> Result<Cost> {
        /* Join the top two operands. */
        let v1 = self.pop()?;
        let v2 = self.pop()?;
        let p = self.allocator.new_pair(v1, v2)?;
        self.push(p)?;
        Ok(0)
    }

    fn eval_op_atom(
        &mut self,
        operator_node: NodePtr,
        operand_list: NodePtr,
        env: NodePtr,
    ) -> Result<Cost> {
        // special case check for quote
        if self.allocator.small_number(operator_node) == Some(self.dialect.quote_kw()) {
            self.push(operand_list)?;
            Ok(QUOTE_COST)
        } else {
            if self.dialect.gc_candidate(self.allocator, operator_node) {
                self.allocator_stack
                    .push(self.allocator.transparent_checkpoint());
                self.op_stack.push(Operation::RestoreAllocator);
                self.account_op_push();
            }

            self.push_env(env)?;
            self.op_stack.push(Operation::Apply);
            self.account_op_push();
            self.push(operator_node)?;
            let mut operands: NodePtr = operand_list;
            while let SExp::Pair(first, rest) = self.allocator.sexp(operands) {
                // We evaluate every entry in the argument list (using the
                // environment at the top of the env_stack) The resulting return
                // values are arranged in a list. the top item on the stack is
                // the resulting list, and below it is the next pair to
                // evaluated.
                //
                // each evaluation pops both, pushes the result list
                // back, evaluates and then executes the Cons operation
                // to add the most recent result to the list. Leaving
                // the new list at the top of the stack for the next
                // pair to be evaluated.
                self.op_stack.push(Operation::SwapEval);
                self.account_op_push();
                self.push(first)?;
                operands = rest;
            }
            // ensure a correct nil terminator
            if self.allocator.atom_len(operands) != 0 {
                Err(EvalErr::InvalidNilTerminator(operand_list))
            } else {
                self.push(self.allocator.nil())?;
                Ok(OP_COST)
            }
        }
    }

    fn eval_pair(&mut self, program: NodePtr, env: NodePtr) -> Result<Cost> {
        let (enabled, evicted) = self.diagnostics.push(program, env);
        if enabled {
            self.op_stack.push(Operation::PopDiagnosticFrame(evicted));
            self.account_op_push();
        }

        #[cfg(feature = "pre-eval")]
        if let Some(pre_eval) = &self.pre_eval
            && let Some(post_eval) = pre_eval(self.allocator, program, env)?
        {
            self.posteval_stack.push(post_eval);
            self.op_stack.push(Operation::PostEval);
        };

        // put a bunch of ops on op_stack
        let SExp::Pair(op_node, op_list) = self.allocator.sexp(program) else {
            // the program is just a bitfield path through the env tree
            #[cfg(not(feature = "no-fastpath"))]
            let r = match self.allocator.node(program) {
                NodeVisitor::Buffer(buf) => traverse_path(self.allocator, buf, env)?,
                NodeVisitor::U32(val) => traverse_path_fast(self.allocator, val, env)?,
                NodeVisitor::Pair(_, _) => {
                    return Err(EvalErr::InvalidOpArg(
                        program,
                        "expected atom, got pair".to_string(),
                    ))?;
                }
            };

            #[cfg(feature = "no-fastpath")]
            let r: Reduction = traverse_path(self.allocator, &self.allocator.atom(program), env)?;

            self.push(r.1)?;
            return Ok(r.0);
        };

        match self.allocator.sexp(op_node) {
            SExp::Pair(new_operator, _) => {
                let [inner] = get_args::<1>(
                    self.allocator,
                    op_node,
                    "in the ((X)...) syntax, the inner list",
                )?;
                if let SExp::Pair(_, _) = self.allocator.sexp(inner) {
                    return Err(EvalErr::InvalidOpArg(
                        program,
                        "in ((X)...) syntax X must be lone atom".to_string(),
                    ));
                }
                self.push_env(env)?;
                self.push(new_operator)?;
                self.push(op_list)?;
                self.op_stack.push(Operation::Apply);
                self.account_op_push();
                Ok(APPLY_COST)
            }
            SExp::Atom => self.eval_op_atom(op_node, op_list, env),
        }
    }

    fn swap_eval_op(&mut self) -> Result<Cost> {
        let v2 = self.pop()?;
        let program: NodePtr = self.pop()?;
        let env: NodePtr = *self.env_stack.last().ok_or(EvalErr::InternalError(
            program,
            "environment stack empty".to_string(),
        ))?;
        self.push(v2)?;

        // on the way back, build a list from the values
        self.op_stack.push(Operation::Cons);
        self.account_op_push();

        self.eval_pair(program, env)
    }

    fn parse_softfork_arguments(&self, args: NodePtr) -> Result<(OperatorSet, NodePtr, NodePtr)> {
        let [_cost, extension, program, env] = get_args::<4>(self.allocator, args, "softfork")?;

        let extension = self.dialect.softfork_extension(uint_atom::<4>(
            self.allocator,
            extension,
            "softfork",
            self.dialect.flags(),
        )? as u32);
        if extension == OperatorSet::Default {
            Err(EvalErr::UnknownSoftforkExtension)
        } else {
            Ok((extension, program, env))
        }
    }

    fn apply_op(&mut self, current_cost: Cost, max_cost: Cost) -> Result<Cost> {
        let operand_list = self.pop()?;
        let operator = self.pop()?;
        if self.env_stack.pop().is_none() {
            return Err(EvalErr::InternalError(
                operator,
                "environment stack empty".to_string(),
            ));
        }
        let op_atom = self.allocator.small_number(operator);

        if op_atom == Some(self.dialect.apply_kw()) {
            let [new_operator, env] = get_args::<2>(self.allocator, operand_list, "apply")?;
            self.eval_pair(new_operator, env).map(|c| c + APPLY_COST)
        } else if op_atom == Some(self.dialect.softfork_kw()) {
            let expected_cost = uint_atom::<8>(
                self.allocator,
                first(self.allocator, operand_list)?,
                "softfork",
                self.dialect.flags(),
            )?;
            if expected_cost > max_cost {
                return Err(EvalErr::CostExceeded);
            }
            if expected_cost == 0 {
                return Err(EvalErr::CostExceeded);
            }

            // we can't blindly propagate errors here, since we handle errors
            // differently depending on whether we allow unknown ops or not
            let (ext, prg, env) = match self.parse_softfork_arguments(operand_list) {
                Ok(ret_values) => ret_values,
                Err(err) => {
                    if self.dialect.allow_unknown_ops() {
                        // In this case, we encountered a softfork invocation
                        // that doesn't pass the correct arguments.
                        // if we're in consensus mode, we have to accept this as
                        // something we don't understand
                        self.push(self.allocator.nil())?;
                        return Ok(expected_cost);
                    }
                    return Err(err);
                }
            };

            if self.dialect.flags().contains(ClvmFlags::LIMIT_SOFTFORK)
                && self.softfork_stack.len() >= 20
            {
                return Err(EvalErr::SoftforkStackDepthExceeded);
            }

            let expected_cost = if matches!(ext, OperatorSet::PreHardFork) {
                // if this soft-fork uses a pre-hard fork extension, its specified
                // cost is ignored, both for purposes of validating the true cost of
                // the program when we exit the soft-fork and for setting a new
                // upper limit on the execution cost. When we don't have a
                // limit, use the same limit as the current soft-fork, or the
                // default max_cost
                if let Some(sf) = self.softfork_stack.last() {
                    sf.expected_cost
                } else {
                    current_cost + max_cost
                }
            } else {
                current_cost + expected_cost
            };

            self.softfork_stack.push(SoftforkGuard {
                expected_cost,
                allocator_state: self.allocator.checkpoint(),
                operator_set: ext,
                #[cfg(test)]
                start_cost: current_cost,
            });

            // once the softfork guard exits, we need to ensure the cost that was
            // specified match the true cost. We also free heap allocations
            self.op_stack.push(Operation::ExitGuard);

            let guard_cost = if self.dialect.flags().contains(ClvmFlags::NEW_COST_MODEL) {
                NEW_GUARD_COST
            } else {
                GUARD_COST
            };
            self.eval_pair(prg, env).map(|c| c + guard_cost)
        } else {
            let current_extensions = if let Some(sf) = self.softfork_stack.last() {
                sf.operator_set
            } else {
                OperatorSet::Default
            };

            let r = self.dialect.op(
                self.allocator,
                operator,
                operand_list,
                max_cost,
                current_extensions,
            )?;
            self.push(r.1)?;
            Ok(r.0)
        }
    }

    fn exit_guard(&mut self, current_cost: Cost) -> Result<Cost> {
        // this is called when we are done executing a softfork program.
        // This is when we have to validate the cost
        let guard = self
            .softfork_stack
            .pop()
            .expect("internal error. exiting a softfork that's already been popped");

        if !guard.cost_exempt() && current_cost != guard.expected_cost {
            #[cfg(test)]
            println!(
                "actual cost: {} specified cost: {}",
                current_cost - guard.start_cost,
                guard.expected_cost - guard.start_cost
            );
            return Err(EvalErr::SoftforkCostMismatch);
        }

        // restore the allocator to the state when we entered the softfork guard
        // This is an optimization to reclaim all heap space allocated by the
        // softfork program. Since the softfork always return nil, no value can
        // escape the softfork program, and it's therefore safe to restore the
        // heap
        if self
            .dialect
            .flags()
            .contains(ClvmFlags::SOFTFORK_ACCOUNTING)
        {
            self.allocator
                .restore_transparent_checkpoint(guard.allocator_state.as_transparent());
        } else {
            self.allocator.restore_checkpoint(&guard.allocator_state);
        }

        // the softfork always returns nil, pop the value pushed by the
        // evaluation of the program and push nil instead
        self.pop()
            .expect("internal error, softfork program did not push value onto stack");

        self.push(self.allocator.nil())?;

        Ok(0)
    }

    pub fn run_program(&mut self, program: NodePtr, env: NodePtr, max_cost: Cost) -> Response {
        self.val_stack = vec![];
        self.op_stack = vec![];

        // max_cost is always in effect, and necessary to prevent wrap-around of
        // the cost integer.
        let max_cost = if max_cost == 0 { Cost::MAX } else { max_cost };
        // We would previously allocate an atom to hold the max cost for the program.
        // Since we don't anymore we need to increment the ghost atom counter to remain
        // backwards compatible with the atom count limit
        self.allocator.add_ghost_atom(1)?;
        let mut cost: Cost = 0;

        // Monotonic start time for optional wall-clock timeout. Instant is
        // guaranteed not to go backwards across sleep/NTP adjustments.
        let timeout = self.timeout.map(|limit| (limit, Instant::now()));
        let mut next_timeout_check = TIMEOUT_CHECK_INTERVAL;

        cost += self.eval_pair(program, env)?;

        loop {
            // if we are in a softfork guard, temporarily use the guard's
            // expected cost as the upper limit. This lets us fail early in case
            // it's wrong. It's guaranteed to be <= max_cost, because we check
            // that when entering the softfork guard
            let effective_max_cost = if let Some(sf) = self.softfork_stack.last() {
                sf.expected_cost
            } else {
                max_cost
            };

            if cost > effective_max_cost {
                return Err(EvalErr::CostExceeded);
            }

            // Check wall-clock timeout every TIMEOUT_CHECK_INTERVAL cost units
            // rather than on every operator, to keep the clock read cheap.
            if let Some((limit, start)) = timeout
                && cost >= next_timeout_check
            {
                if start.elapsed() > limit {
                    return Err(EvalErr::Timeout);
                }
                next_timeout_check = cost + TIMEOUT_CHECK_INTERVAL;
            }

            let top = self.op_stack.pop();
            let op = match top {
                Some(f) => f,
                None => break,
            };
            cost += match op {
                Operation::Apply => self.apply_op(cost, effective_max_cost - cost)?,
                Operation::ExitGuard => self.exit_guard(cost)?,
                Operation::Cons => self.cons_op()?,
                Operation::SwapEval => self.swap_eval_op()?,
                Operation::RestoreAllocator => {
                    let Some(checkpoint) = self.allocator_stack.pop() else {
                        return Err(EvalErr::InternalError(
                            NodePtr::NIL,
                            "allocator checkpoint stack empty".to_string(),
                        ));
                    };
                    let Some(&top) = self.val_stack.last() else {
                        return Err(EvalErr::InternalError(
                            NodePtr::NIL,
                            "value stack empty".to_string(),
                        ));
                    };
                    match self.allocator.maybe_restore_with_node(&checkpoint, top)? {
                        MaybeRestore::NoReplace => {}
                        MaybeRestore::Replace(new_node) => {
                            self.val_stack.pop().unwrap();
                            self.val_stack.push(new_node);
                        }
                        MaybeRestore::Aborted => {}
                    }
                    0
                }
                Operation::PopDiagnosticFrame(evicted) => {
                    self.diagnostics.pop(evicted);
                    0
                }
                #[cfg(feature = "pre-eval")]
                Operation::PostEval => {
                    let f = self.posteval_stack.pop().unwrap();
                    let peek: Option<NodePtr> = self.val_stack.last().copied();
                    f(self.allocator, peek);
                    0
                }
            };
        }
        self.allocator.clear_validation_caches();
        Ok(Reduction(cost, self.pop()?))
    }
}

pub fn run_program<'a, D: Dialect>(
    allocator: &'a mut Allocator,
    dialect: &'a D,
    program: NodePtr,
    env: NodePtr,
    max_cost: Cost,
) -> Response {
    let mut rpc = RunProgramContext::new(allocator, dialect);
    rpc.run_program(program, env, max_cost)
}

/// Run a program with a wall-clock timeout.
///
/// The timeout is checked with a monotonic clock roughly every 1_000_000 cost
/// units. Programs that finish before the first check threshold are unaffected.
/// If the elapsed time exceeds `timeout`, returns [`EvalErr::Timeout`].
pub fn run_program_with_timeout<'a, D: Dialect>(
    allocator: &'a mut Allocator,
    dialect: &'a D,
    program: NodePtr,
    env: NodePtr,
    max_cost: Cost,
    timeout: Duration,
) -> Response {
    let mut rpc = RunProgramContext::new_with_timeout(allocator, dialect, timeout);
    rpc.run_program(program, env, max_cost)
}

/// Run a program and capture the active raw evaluation frames on failure.
///
/// Frames are ordered from oldest to newest. At most `max_frames` of the most
/// recent active frames are retained, and `truncated` reports the number of
/// older active frames omitted from the result.
pub fn run_program_with_diagnostics<'a, D: Dialect>(
    allocator: &'a mut Allocator,
    dialect: &'a D,
    program: NodePtr,
    env: NodePtr,
    max_cost: Cost,
    max_frames: usize,
) -> DiagnosticResponse {
    let mut rpc = RunProgramContext {
        allocator,
        dialect,
        val_stack: Vec::new(),
        env_stack: Vec::new(),
        op_stack: Vec::new(),
        softfork_stack: Vec::new(),
        allocator_stack: Vec::new(),
        timeout: None,
        diagnostics: DiagnosticState::new(max_frames),
        #[cfg(feature = "counters")]
        counters: Counters::new(),
        #[cfg(feature = "pre-eval")]
        pre_eval: None,
        #[cfg(feature = "pre-eval")]
        posteval_stack: Vec::new(),
    };
    match rpc.run_program(program, env, max_cost) {
        Ok(reduction) => Ok(reduction),
        Err(error) => Err(rpc.diagnostics.failure(error)),
    }
}

#[cfg(feature = "pre-eval")]
pub fn run_program_with_pre_eval<'a, D: Dialect>(
    allocator: &'a mut Allocator,
    dialect: &'a D,
    program: NodePtr,
    env: NodePtr,
    max_cost: Cost,
    pre_eval: Option<PreEval>,
) -> Response {
    let mut rpc = RunProgramContext::new_with_pre_eval(allocator, dialect, pre_eval);
    rpc.run_program(program, env, max_cost)
}

#[cfg(feature = "counters")]
pub fn run_program_with_counters<'a, D: Dialect>(
    allocator: &'a mut Allocator,
    dialect: &'a D,
    program: NodePtr,
    env: NodePtr,
    max_cost: Cost,
) -> (Counters, Response) {
    let mut rpc = RunProgramContext::new(allocator, dialect);
    let ret = rpc.run_program(program, env, max_cost);
    rpc.counters.atom_count = rpc.allocator.atom_count() as u32;
    rpc.counters.allocated_atom_count = rpc.allocator.allocated_atom_count() as u32;
    rpc.counters.pair_count = rpc.allocator.pair_count() as u32;
    rpc.counters.allocated_pair_count = rpc.allocator.allocated_pair_count() as u32;
    rpc.counters.heap_size = rpc.allocator.heap_size() as u32;
    rpc.counters.max_atom_count = rpc.allocator.max_atom_count() as u32;
    rpc.counters.max_pair_count = rpc.allocator.max_pair_count() as u32;
    rpc.counters.max_heap_size = rpc.allocator.max_heap_size() as u32;
    (rpc.counters, ret)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::chia_dialect::ClvmFlags;
    use crate::test_ops::parse_exp;

    use rstest::rstest;

    struct RunProgramTest<'a> {
        prg: &'a str,
        args: &'a str,
        flags: ClvmFlags,
        result: Option<&'a str>,
        cost: Cost,
        err: &'a str,
    }

    const TEST_CASES: &[RunProgramTest] = &[
        RunProgramTest {
            prg: "(/ (q . 10) (q . -3))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("-4"),
            cost: 1047,
            err: "",
        },
        RunProgramTest {
            prg: "(/ (q . -10) (q . 3))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("-4"),
            cost: 1047,
            err: "",
        },
        RunProgramTest {
            prg: "(/ (q . -1) (q . 2))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("-1"),
            cost: 1047,
            err: "",
        },
        // (mod (X N) (defun sum (X N) (if (= N 0) 1 (+ X (sum X (- N 1))))) (sum X N))
        RunProgramTest {
            prg: "(a (q 2 2 (c 2 (c 5 (c 11 ())))) (c (q 2 (i (= 11 ()) (q 1 . 1) (q 16 5 (a 2 (c 2 (c 5 (c (- 11 (q . 1)) ())))))) 1) 1))",
            args: "(5033 1000)",
            flags: ClvmFlags::empty(),
            result: Some("0x4ccc29"),
            cost: 2546283,
            err: "",
        },
        // '
        RunProgramTest {
            prg: "(= (point_add (pubkey_for_exp (q . -2)) (pubkey_for_exp (q . 5))) (pubkey_for_exp (q . 3)))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("1"),
            cost: 6768556,
            err: "",
        },
        RunProgramTest {
            prg: "(= (point_add (pubkey_for_exp (q . 2)) (pubkey_for_exp (q . 3))) (pubkey_for_exp (q . 5)))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("1"),
            cost: 6768556,
            err: "",
        },
        RunProgramTest {
            prg: "(point_add (pubkey_for_exp (q . 1)) (pubkey_for_exp (q . 2)))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some(
                "0x89ece308f9d1f0131765212deca99697b112d61f9be9a5f1f3780a51335b3ff981747a0b2ca2179b96d2c0c9024e5224",
            ),
            cost: 5442073,
            err: "",
        },
        RunProgramTest {
            prg: "(f (f (q . ((100 200 300) 400 500))))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("0x64"),
            cost: 82,
            err: "",
        },
        RunProgramTest {
            prg: "(= (f 1) (+ (f (r 1)) (f (r (r 1)))))",
            args: "(7 3 3)",
            flags: ClvmFlags::empty(),
            result: Some("()"),
            cost: 1194,
            err: "",
        },
        RunProgramTest {
            prg: "(= (f 1) (+ (f (r 1)) (f (r (r 1)))))",
            args: "(7 3 4)",
            flags: ClvmFlags::empty(),
            result: Some("1"),
            cost: 1194,
            err: "",
        },
        RunProgramTest {
            prg: "(i (f (r (r 1))) (f 1) (f (r 1)))",
            args: "(200 300 400)",
            flags: ClvmFlags::empty(),
            result: Some("0x00c8"),
            cost: 352,
            err: "",
        },
        RunProgramTest {
            prg: "(i (f (r (r 1))) (f 1) (f (r 1)))",
            args: "(200 300 1)",
            flags: ClvmFlags::empty(),
            result: Some("0x00c8"),
            cost: 352,
            err: "",
        },
        RunProgramTest {
            prg: "(r (r (q . ((100 200 300) 400 500))))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("(500)"),
            cost: 82,
            err: "",
        },
        RunProgramTest {
            prg: "(* (q . 10000000000000000000000000000000000) (q . 10000000000000000000000000000000) (q . 100000000000000000000000000000000000000) (q . 1000000000000000000000000000000) (q . 1000000000000000000000000000000) (q . 1000000000000000000000000000000) (q . 1000000000000000000000000000000) (q . 1000000000000000000000000000000) (q . 1000000000000000000000000000000) (q . 1000000000000000000000000000000) (q . 1000000000000000000000000000000) (q . 1000000000000000000000000000000) (q . 1000000000000000000000000000000) (q . 1000000000000000000000000000000) (q . 1000000000000000000000000000000))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some(
                "0x04261a5c969abab851babdb4f178e63bf2ed3879fc13a4c75622d73c909440a4763849b52e49cd2522500f555f6a3131775f93ddcf24eda7a1dbdf828a033626da873caaaa880a9121f4c44a157973f60443dc53bc99ac12d5bd5fa20a88320ae2ccb8e1b5e792cbf0d001bb0fbd7765d3936e412e2fc8f1267833237237fcb638dda0a7aa674680000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
            ),
            cost: 24255,
            err: "",
        },
        // ## APPLY
        RunProgramTest {
            prg: "(a (q 0x0fffffffff) (q ()))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: None,
            cost: 0,
            err: "invalid operator",
        },
        RunProgramTest {
            prg: "(a (q . 0) (q . 1) (q . 2))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: None,
            cost: 0,
            err: "InvalidOperatorArg: apply takes exactly 2 argument(s)",
        },
        RunProgramTest {
            prg: "(a (q 0x00ffffffffffffffffffff00) (q ()))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: None,
            cost: 0,
            err: "invalid operator",
        },
        RunProgramTest {
            prg: "(a (q . 1))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: None,
            cost: 0,
            err: "InvalidOperatorArg: apply takes exactly 2 argument(s)",
        },
        RunProgramTest {
            prg: "(a (q . 1) (q . (100 200)))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("(100 200)"),
            cost: 175,
            err: "",
        },
        RunProgramTest {
            prg: "(a (q . (+ 2 5)) (q . (20 30)))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("50"),
            cost: 987,
            err: "",
        },
        RunProgramTest {
            prg: "((c (q . (+ (q . 50) 1)) (q . 500)))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: None,
            cost: 0,
            err: "InvalidOperatorArg: in the ((X)...) syntax, the inner list takes exactly 1 argument(s)",
        },
        RunProgramTest {
            prg: "((#c) (q . 3) (q . 4))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("((1 . 3) 1 . 4)"),
            cost: 140,
            err: "",
        },
        RunProgramTest {
            prg: "((#+) 1 2 3)",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("6"),
            cost: 1168,
            err: "",
        },
        RunProgramTest {
            prg: "(a (q . 2) (q . (3 4 5)))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("3"),
            cost: 179,
            err: "",
        },
        // ## PATH LOOKUPS

        // 0
        RunProgramTest {
            prg: "0",
            args: "(((8 . 12) . (10 . 14)) . ((9 . 13) . (11 . 15)))",
            flags: ClvmFlags::empty(),
            result: Some("()"),
            cost: 44,
            err: "",
        },
        // 1
        RunProgramTest {
            prg: "1",
            args: "(((8 . 12) . (10 . 14)) . ((9 . 13) . (11 . 15)))",
            flags: ClvmFlags::empty(),
            result: Some("(((8 . 12) 10 . 14) (9 . 13) 11 . 15)"),
            cost: 44,
            err: "",
        },
        // 2
        RunProgramTest {
            prg: "2",
            args: "(((8 . 12) . (10 . 14)) . ((9 . 13) . (11 . 15)))",
            flags: ClvmFlags::empty(),
            result: Some("((8 . 12) 10 . 14)"),
            cost: 48,
            err: "",
        },
        // 3
        RunProgramTest {
            prg: "3",
            args: "(((8 . 12) . (10 . 14)) . ((9 . 13) . (11 . 15)))",
            flags: ClvmFlags::empty(),
            result: Some("((9 . 13) 11 . 15)"),
            cost: 48,
            err: "",
        },
        // 4
        RunProgramTest {
            prg: "4",
            args: "(((8 . 12) . (10 . 14)) . ((9 . 13) . (11 . 15)))",
            flags: ClvmFlags::empty(),
            result: Some("(8 . 12)"),
            cost: 52,
            err: "",
        },
        // 5
        RunProgramTest {
            prg: "5",
            args: "(((8 . 12) . (10 . 14)) . ((9 . 13) . (11 . 15)))",
            flags: ClvmFlags::empty(),
            result: Some("(9 . 13)"),
            cost: 52,
            err: "",
        },
        // 6
        RunProgramTest {
            prg: "6",
            args: "(((8 . 12) . (10 . 14)) . ((9 . 13) . (11 . 15)))",
            flags: ClvmFlags::empty(),
            result: Some("(10 . 14)"),
            cost: 52,
            err: "",
        },
        // 7
        RunProgramTest {
            prg: "7",
            args: "(((8 . 12) . (10 . 14)) . ((9 . 13) . (11 . 15)))",
            flags: ClvmFlags::empty(),
            result: Some("(11 . 15)"),
            cost: 52,
            err: "",
        },
        RunProgramTest {
            prg: "8",
            args: "(((8 . 12) . (10 . 14)) . ((9 . 13) . (11 . 15)))",
            flags: ClvmFlags::empty(),
            result: Some("8"),
            cost: 56,
            err: "",
        },
        RunProgramTest {
            prg: "9",
            args: "(((8 . 12) . (10 . 14)) . ((9 . 13) . (11 . 15)))",
            flags: ClvmFlags::empty(),
            result: Some("9"),
            cost: 56,
            err: "",
        },
        RunProgramTest {
            prg: "10",
            args: "(((8 . 12) . (10 . 14)) . ((9 . 13) . (11 . 15)))",
            flags: ClvmFlags::empty(),
            result: Some("10"),
            cost: 56,
            err: "",
        },
        RunProgramTest {
            prg: "11",
            args: "(((8 . 12) . (10 . 14)) . ((9 . 13) . (11 . 15)))",
            flags: ClvmFlags::empty(),
            result: Some("11"),
            cost: 56,
            err: "",
        },
        RunProgramTest {
            prg: "12",
            args: "(((8 . 12) . (10 . 14)) . ((9 . 13) . (11 . 15)))",
            flags: ClvmFlags::empty(),
            result: Some("12"),
            cost: 56,
            err: "",
        },
        RunProgramTest {
            prg: "13",
            args: "(((8 . 12) . (10 . 14)) . ((9 . 13) . (11 . 15)))",
            flags: ClvmFlags::empty(),
            result: Some("13"),
            cost: 56,
            err: "",
        },
        RunProgramTest {
            prg: "14",
            args: "(((8 . 12) . (10 . 14)) . ((9 . 13) . (11 . 15)))",
            flags: ClvmFlags::empty(),
            result: Some("14"),
            cost: 56,
            err: "",
        },
        RunProgramTest {
            prg: "15",
            args: "(((8 . 12) . (10 . 14)) . ((9 . 13) . (11 . 15)))",
            flags: ClvmFlags::empty(),
            result: Some("15"),
            cost: 56,
            err: "",
        },
        RunProgramTest {
            prg: "0x00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000001",
            args: "(((0x1337 . (0x1337 . (42 . 0x1337))) . 0x1337) . 0x1337)",
            flags: ClvmFlags::empty(),
            result: Some("(((0x1337 . (0x1337 . (42 . 0x1337))) . 0x1337) . 0x1337)"),
            cost: 536,
            err: "",
        },
        RunProgramTest {
            prg: "0x0000C8C141AB3121E776",
            args: "((0x1337 . (0x1337 . ((0x1337 . (0x1337 . (0x1337 . ((0x1337 . (0x1337 . (0x1337 . (((0x1337 . (0x1337 . (0x1337 . (0x1337 . (((((0x1337 . (((0x1337 . ((((0x1337 . (0x1337 . (((0x1337 . (0x1337 . ((0x1337 . ((0x1337 . ((0x1337 . (0x1337 . ((((((0x1337 . ((0x1337 . ((((((0x1337 . (0x1337 . ((((0x1337 . (((0x1337 . 42) . 0x1337) . 0x1337)) . 0x1337) . 0x1337) . 0x1337))) . 0x1337) . 0x1337) . 0x1337) . 0x1337) . 0x1337)) . 0x1337)) . 0x1337) . 0x1337) . 0x1337) . 0x1337) . 0x1337))) . 0x1337)) . 0x1337)) . 0x1337))) . 0x1337) . 0x1337))) . 0x1337) . 0x1337) . 0x1337)) . 0x1337) . 0x1337)) . 0x1337) . 0x1337) . 0x1337) . 0x1337))))) . 0x1337) . 0x1337)))) . 0x1337)))) . 0x1337))) . 0x1337)",
            flags: ClvmFlags::empty(),
            result: Some("42"),
            cost: 304,
            err: "",
        },
        RunProgramTest {
            prg: "7708975405620101644641102810267383005",
            args: "(0x1337 . ((0x1337 . (0x1337 . (0x1337 . ((0x1337 . (0x1337 . (((0x1337 . ((0x1337 . (0x1337 . (0x1337 . (0x1337 . (0x1337 . ((0x1337 . (0x1337 . ((0x1337 . (((0x1337 . (0x1337 . (0x1337 . ((0x1337 . (((0x1337 . (((0x1337 . (0x1337 . (0x1337 . (0x1337 . ((0x1337 . ((0x1337 . (((((0x1337 . ((0x1337 . ((0x1337 . (0x1337 . (0x1337 . (((0x1337 . (0x1337 . ((0x1337 . (0x1337 . ((((0x1337 . (0x1337 . (0x1337 . (0x1337 . (((((0x1337 . (0x1337 . (0x1337 . (0x1337 . (0x1337 . (((((0x1337 . (((((0x1337 . ((0x1337 . (0x1337 . ((((0x1337 . ((((0x1337 . ((0x1337 . ((0x1337 . ((0x1337 . (0x1337 . (0x1337 . ((((0x1337 . (0x1337 . ((0x1337 . (((0x1337 . (0x1337 . (((0x1337 . (0x1337 . (0x1337 . (42 . 0x1337)))) . 0x1337) . 0x1337))) . 0x1337) . 0x1337)) . 0x1337))) . 0x1337) . 0x1337) . 0x1337)))) . 0x1337)) . 0x1337)) . 0x1337)) . 0x1337) . 0x1337) . 0x1337)) . 0x1337) . 0x1337) . 0x1337))) . 0x1337)) . 0x1337) . 0x1337) . 0x1337) . 0x1337)) . 0x1337) . 0x1337) . 0x1337) . 0x1337)))))) . 0x1337) . 0x1337) . 0x1337) . 0x1337))))) . 0x1337) . 0x1337) . 0x1337))) . 0x1337))) . 0x1337) . 0x1337)))) . 0x1337)) . 0x1337)) . 0x1337) . 0x1337) . 0x1337) . 0x1337)) . 0x1337)) . 0x1337))))) . 0x1337) . 0x1337)) . 0x1337) . 0x1337)) . 0x1337)))) . 0x1337) . 0x1337)) . 0x1337))) . 0x1337)))))) . 0x1337)) . 0x1337) . 0x1337))) . 0x1337)))) . 0x1337))",
            flags: ClvmFlags::empty(),
            result: Some("42"),
            cost: 532,
            err: "",
        },
        RunProgramTest {
            prg: "1",
            args: "1",
            flags: ClvmFlags::empty(),
            result: Some("1"),
            cost: 44,
            err: "",
        },
        RunProgramTest {
            prg: "(> 3 3)",
            args: "()",
            flags: ClvmFlags::empty(),
            result: None,
            cost: 0,
            err: "path into atom",
        },
        // ## SOFTFORK

        // the arguments to softfork are checked in mempool mode, but in consensus
        // mode, only the cost argument is
        RunProgramTest {
            prg: "(softfork (q . 979))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("()"),
            cost: 1000,
            err: "",
        },
        RunProgramTest {
            prg: "(softfork (q . 979))",
            args: "()",
            flags: ClvmFlags::NO_UNKNOWN_OPS,
            result: None,
            cost: 1000,
            err: "InvalidOperatorArg: softfork takes exactly 4 argument(s)",
        },
        RunProgramTest {
            prg: "(softfork (q . 959) (q . 9))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("()"),
            cost: 1000,
            err: "",
        },
        RunProgramTest {
            prg: "(softfork (q . 959) (q . 9))",
            args: "()",
            flags: ClvmFlags::NO_UNKNOWN_OPS,
            result: None,
            cost: 1000,
            err: "InvalidOperatorArg: softfork takes exactly 4 argument(s)",
        },
        RunProgramTest {
            prg: "(softfork (q . 939) (q . 9) (q x))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("()"),
            cost: 1000,
            err: "",
        },
        RunProgramTest {
            prg: "(softfork (q . 939) (q . 9) (q x))",
            args: "()",
            flags: ClvmFlags::NO_UNKNOWN_OPS,
            result: None,
            cost: 1000,
            err: "InvalidOperatorArg: softfork takes exactly 4 argument(s)",
        },
        // this is a valid invocation, but we don't implement any extensions (yet)
        // so the extension specifier 0 is still unknown
        RunProgramTest {
            prg: "(softfork (q . 919) (q . 9) (q x) (q . ()))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("()"),
            cost: 1000,
            err: "",
        },
        // when parsing the cost argument, we ignore redundant leading zeroes
        RunProgramTest {
            prg: "(softfork (q . 0x00000397) (q . 9) (q x) (q . ()))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("()"),
            cost: 1000,
            err: "",
        },
        RunProgramTest {
            prg: "(softfork (q . 919) (q . 9) (q x) (q . ()))",
            args: "()",
            flags: ClvmFlags::NO_UNKNOWN_OPS,
            result: None,
            cost: 1000,
            err: "unknown softfork extension",
        },
        // this is a valid invocation, but we don't implement any extensions (yet)
        RunProgramTest {
            prg: "(softfork (q . 919) (q . 0x00ffffffff) (q x) (q . ()))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("()"),
            cost: 1000,
            err: "",
        },
        RunProgramTest {
            prg: "(softfork (q . 919) (q . 0x00ffffffff) (q x) (q . ()))",
            args: "()",
            flags: ClvmFlags::NO_UNKNOWN_OPS,
            result: None,
            cost: 1000,
            err: "unknown softfork extension",
        },
        // we don't allow negative "extension" parameters
        RunProgramTest {
            prg: "(softfork (q . 919) (q . -1) (q x) (q . ()))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("()"),
            cost: 1000,
            err: "",
        },
        RunProgramTest {
            prg: "(softfork (q . 919) (q . -1) (q x) (q . ()))",
            args: "()",
            flags: ClvmFlags::NO_UNKNOWN_OPS,
            result: None,
            cost: 1000,
            err: "InvalidOperatorArg: softfork requires positive int arg",
        },
        // we don't allow "extension" parameters > u32::MAX
        RunProgramTest {
            prg: "(softfork (q . 919) (q . 0x0100000000) (q x) (q . ()))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("()"),
            cost: 1000,
            err: "",
        },
        RunProgramTest {
            prg: "(softfork (q . 919) (q . 0x0100000000) (q x) (q . ()))",
            args: "()",
            flags: ClvmFlags::NO_UNKNOWN_OPS,
            result: None,
            cost: 1000,
            err: "InvalidOperatorArg: softfork requires u32 arg (with no leading zeros)",
        },
        // we don't allow pairs as extension specifier
        RunProgramTest {
            prg: "(softfork (q . 919) (q 1 2 3) (q x) (q . ()))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("()"),
            cost: 1000,
            err: "",
        },
        RunProgramTest {
            prg: "(softfork (q . 919) (q 1 2 3) (q x) (q . ()))",
            args: "()",
            flags: ClvmFlags::NO_UNKNOWN_OPS,
            result: None,
            cost: 1000,
            err: "InvalidOperatorArg: Requires Int Argument: softfork",
        },
        // the cost value is checked in consensus mode as well
        RunProgramTest {
            prg: "(softfork (q . 1000))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: None,
            cost: 1000,
            err: "cost exceeded or below zero",
        },
        // the cost parameter is mandatory
        RunProgramTest {
            prg: "(softfork)",
            args: "()",
            flags: ClvmFlags::empty(),
            result: None,
            cost: 0,
            err: "InvalidOperatorArg: first of non-cons",
        },
        RunProgramTest {
            prg: "(softfork (q . 0))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: None,
            cost: 1000,
            err: "cost exceeded or below zero",
        },
        // negative costs are not allowed
        RunProgramTest {
            prg: "(softfork (q . -1))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: None,
            cost: 1000,
            err: "InvalidOperatorArg: softfork requires positive int arg",
        },
        RunProgramTest {
            prg: "(softfork (q 1 2 3))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: None,
            cost: 1000,
            err: "InvalidOperatorArg: Requires Int Argument: softfork",
        },
        // test mismatching cost
        RunProgramTest {
            prg: "(softfork (q . 160) (q . 0) (q . (q . 42)) (q . ()))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("()"),
            cost: 241,
            err: "",
        },
        // the program under the softfork is restricted by the specified cost
        RunProgramTest {
            prg: "(softfork (q . 159) (q . 0) (q . (q . 42)) (q . ()))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: None,
            cost: 241,
            err: "cost exceeded or below zero",
        },
        // the cost specified on the softfork must match exactly the cost of
        // executing the program
        RunProgramTest {
            prg: "(softfork (q . 161) (q . 0) (q . (q . 42)) (q . ()))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: None,
            cost: 10000,
            err: "softfork specified cost mismatch",
        },
        // with NEW_COST_MODEL, a non-grandfathered extension (9) still requires
        // exact cost match. In consensus mode the unknown extension is ignored
        // but the specified cost is still consumed.
        RunProgramTest {
            prg: "(softfork (q . 919) (q . 9) (q x) (q . ()))",
            args: "()",
            flags: ClvmFlags::NEW_COST_MODEL,
            result: Some("()"),
            cost: 1000,
            err: "",
        },
        // in mempool mode with NEW_COST_MODEL, unknown extensions are rejected
        RunProgramTest {
            prg: "(softfork (q . 919) (q . 9) (q x) (q . ()))",
            args: "()",
            flags: ClvmFlags::NEW_COST_MODEL.union(ClvmFlags::NO_UNKNOWN_OPS),
            result: None,
            cost: 1000,
            err: "unknown softfork extension",
        },
        // with NEW_COST_MODEL, specifying a cost lower than actual also
        // succeeds for grandfathered extensions because the specified cost is
        // not used as a budget limit inside the guard (cost_exempt = true)
        RunProgramTest {
            prg: "(softfork (q . 100) (q . 0) (q . (q . 42)) (q . ()))",
            args: "()",
            flags: ClvmFlags::NEW_COST_MODEL,
            result: Some("()"),
            cost: 601,
            err: "",
        },
        RunProgramTest {
            prg: "(softfork (q . 100) (q . 1) (q . (q . 42)) (q . ()))",
            args: "()",
            flags: ClvmFlags::NEW_COST_MODEL,
            result: Some("()"),
            cost: 601,
            err: "",
        },
        // without the flag to enable the keccak extensions, it's an unknown extension
        RunProgramTest {
            prg: "(softfork (q . 161) (q . 2) (q . (q . 42)) (q . ()))",
            args: "()",
            flags: ClvmFlags::NO_UNKNOWN_OPS,
            result: None,
            cost: 10000,
            err: "unknown softfork extension",
        },
        // coinid is also available under softfork extension 1
        RunProgramTest {
            prg: "(softfork (q . 1432) (q . 1) (q a (i (= (coinid (q . 0x1234500000000000000000000000000000000000000000000000000000000000) (q . 0x6789abcdef000000000000000000000000000000000000000000000000000000) (q . 123456789)) (q . 0x69bfe81b052bfc6bd7f3fb9167fec61793175b897c16a35827f947d5cc98e4bc)) (q . 0) (q x)) (q . ())) (q . ()))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("()"),
            cost: 1513,
            err: "",
        },
        // keccak256 is available when the softfork has activated
        RunProgramTest {
            prg: "(softfork (q . 1134) (q . 1) (q a (i (= (keccak256 (q . \"foobar\")) (q . 0x38d18acb67d25c8bb9942764b62f18e17054f66a817bd4295423adf9ed98873e)) (q . 0) (q x)) (q . ())) (q . ()))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("()"),
            cost: 1215,
            err: "",
        },
        // make sure keccak is actually executed, by comparing with the wrong output
        RunProgramTest {
            prg: "(softfork (q . 1134) (q . 1) (q a (i (= (keccak256 (q . \"foobar\")) (q . 0x58d18acb67d25c8bb9942764b62f18e17054f66a817bd4295423adf9ed98873e)) (q . 0) (q x)) (q . ())) (q . ()))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: None,
            cost: 1215,
            err: "clvm raise",
        },
        // === HARD FORK ===
        // new operators *outside* the softfork guard

        // keccak256 is available outside the guard with the appropriate flag
        RunProgramTest {
            prg: "(a (i (= (keccak256 (q . \"foobar\")) (q . 0x38d18acb67d25c8bb9942764b62f18e17054f66a817bd4295423adf9ed98873e)) (q . 0) (q x)) (q . ()))",
            args: "()",
            flags: ClvmFlags::ENABLE_KECCAK_OPS_OUTSIDE_GUARD,
            result: Some("()"),
            cost: 994,
            err: "",
        },
        // coinid extension
        // make sure we can execute the coinid operator under softfork 0
        // this program raises an exception if the computed coin ID matches the
        // expected
        RunProgramTest {
            prg: "(softfork (q . 1432) (q . 0) (q a (i (= (coinid (q . 0x1234500000000000000000000000000000000000000000000000000000000000) (q . 0x6789abcdef000000000000000000000000000000000000000000000000000000) (q . 123456789)) (q . 0x69bfe81b052bfc6bd7f3fb9167fec61793175b897c16a35827f947d5cc98e4bc)) (q x) (q . 0)) (q . ())) (q . ()))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: None,
            cost: 1513,
            err: "clvm raise",
        },
        // also test the opposite. This program is the same as above but it raises
        // if the coin ID is a mismatch
        RunProgramTest {
            prg: "(softfork (q . 1432) (q . 0) (q a (i (= (coinid (q . 0x1234500000000000000000000000000000000000000000000000000000000000) (q . 0x6789abcdef000000000000000000000000000000000000000000000000000000) (q . 123456789)) (q . 0x69bfe81b052bfc6bd7f3fb9167fec61793175b897c16a35827f947d5cc98e4bc)) (q . 0) (q x)) (q . ())) (q . ()))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("()"),
            cost: 1513,
            err: "",
        },
        // coinid operator after hardfork, where coinid is available outside the
        // softfork guard.
        RunProgramTest {
            prg: "(coinid (q . 0x1234500000000000000000000000000000000000000000000000000000000000) (q . 0x6789abcdef000000000000000000000000000000000000000000000000000000) (q . 123456789))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("0x69bfe81b052bfc6bd7f3fb9167fec61793175b897c16a35827f947d5cc98e4bc"),
            cost: 861,
            err: "",
        },
        RunProgramTest {
            prg: "(coinid (q . 0x1234500000000000000000000000000000000000000000000000000000000000) (q . 0x6789abcdef000000000000000000000000000000000000000000000000000000) (q . 0x000123456789))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: None,
            cost: 861,
            err: "InvalidOperatorArg: CoinID Error: Invalid Amount: Amount has leading zeroes",
        },
        // secp261k1
        RunProgramTest {
            prg: "(secp256k1_verify (q . 0x02888b0c110ef0b4962e3fc6929cbba7a8bb25b4b2c885f55c76365018c909b439) (q . 0x74c2941eb2ebe5aa4f2287a4c5e506a6290c045004058de97a7edf0122548668) (q . 0x1acb7a6e062e78ccd4237b12c22f02b5a8d9b33cb3ba13c35e88e036baa1cbca75253bb9a96ffc48b43196c69c2972d8f965b1baa4e52348d8081cde65e6c018))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("0"),
            cost: 1300061,
            err: "",
        },
        // invalid signature
        RunProgramTest {
            prg: "(secp256k1_verify (q . 0x02888b0c110ef0b4962e3fc6929cbba7a8bb25b4b2c885f55c76365018c909b439) (q . 0x74c2941eb2ebe5aa4f2287a4c5e506a6290c045004058de97a7edf0122548668) (q . 0x1acb7a6e062e78ccd4237b12c22f02b5a8d9b33cb3ba13c35e88e036baa1cbca75253bb9a96ffc48b43196c69c2972d8f965b1baa4e52348d8081cde65e6c019))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: None,
            cost: 0,
            err: "Secp256 Verify Error: failed",
        },
        // secp261r1
        RunProgramTest {
            prg: "(secp256r1_verify (q . 0x0437a1674f3883b7171a11a20140eee014947b433723cf9f181a18fee4fcf96056103b3ff2318f00cca605e6f361d18ff0d2d6b817b1fa587e414f8bb1ab60d2b9) (q . 0x9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08) (q . 0xe8de121f4cceca12d97527cc957cca64a4bcfc685cffdee051b38ee81cb22d7e2c187fec82c731018ed2d56f08a4a5cbc40c5bfe9ae18c02295bb65e7f605ffc))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: Some("0"),
            cost: 1850061,
            err: "",
        },
        // invalid signature
        RunProgramTest {
            prg: "(secp256r1_verify (q . 0x0437a1674f3883b7171a11a20140eee014947b433723cf9f181a18fee4fcf96056103b3ff2318f00cca605e6f361d18ff0d2d6b817b1fa587e414f8bb1ab60d2b9) (q . 0x9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08) (q . 0xe8de121f4cceca12d97527cc957cca64a4bcfc685cffdee051b38ee81cb22d7e2c187fec82c731018ed2d56f08a4a5cbc40c5bfe9ae18c02295bb65e7f605ffd))",
            args: "()",
            flags: ClvmFlags::empty(),
            result: None,
            cost: 0,
            err: "Secp256 Verify Error: failed",
        },
        // Opcode 64 (secp256k1_verify) with ENABLE_SECP_OPS
        RunProgramTest {
            prg: "(secp256k1_verify_64 (q . 0x02888b0c110ef0b4962e3fc6929cbba7a8bb25b4b2c885f55c76365018c909b439) (q . 0x74c2941eb2ebe5aa4f2287a4c5e506a6290c045004058de97a7edf0122548668) (q . 0x1acb7a6e062e78ccd4237b12c22f02b5a8d9b33cb3ba13c35e88e036baa1cbca75253bb9a96ffc48b43196c69c2972d8f965b1baa4e52348d8081cde65e6c018))",
            args: "()",
            flags: ClvmFlags::ENABLE_SECP_OPS,
            result: Some("0"),
            cost: 1300061,
            err: "",
        },
        // Opcode 65 (secp256r1_verify) with ENABLE_SECP_OPS
        RunProgramTest {
            prg: "(secp256r1_verify_65 (q . 0x0437a1674f3883b7171a11a20140eee014947b433723cf9f181a18fee4fcf96056103b3ff2318f00cca605e6f361d18ff0d2d6b817b1fa587e414f8bb1ab60d2b9) (q . 0x9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08) (q . 0xe8de121f4cceca12d97527cc957cca64a4bcfc685cffdee051b38ee81cb22d7e2c187fec82c731018ed2d56f08a4a5cbc40c5bfe9ae18c02295bb65e7f605ffc))",
            args: "()",
            flags: ClvmFlags::ENABLE_SECP_OPS,
            result: Some("0"),
            cost: 1850061,
            err: "",
        },
        // Opcode 64 without ENABLE_SECP_OPS is unimplemented
        RunProgramTest {
            prg: "(secp256k1_verify_64 (q . 0x02888b0c110ef0b4962e3fc6929cbba7a8bb25b4b2c885f55c76365018c909b439) (q . 0x74c2941eb2ebe5aa4f2287a4c5e506a6290c045004058de97a7edf0122548668) (q . 0x1acb7a6e062e78ccd4237b12c22f02b5a8d9b33cb3ba13c35e88e036baa1cbca75253bb9a96ffc48b43196c69c2972d8f965b1baa4e52348d8081cde65e6c018))",
            args: "()",
            flags: ClvmFlags::NO_UNKNOWN_OPS,
            result: None,
            cost: 0,
            err: "unimplemented operator",
        },
        // Opcode 65 without ENABLE_SECP_OPS is unimplemented
        RunProgramTest {
            prg: "(secp256r1_verify_65 (q . 0x0437a1674f3883b7171a11a20140eee014947b433723cf9f181a18fee4fcf96056103b3ff2318f00cca605e6f361d18ff0d2d6b817b1fa587e414f8bb1ab60d2b9) (q . 0x9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08) (q . 0xe8de121f4cceca12d97527cc957cca64a4bcfc685cffdee051b38ee81cb22d7e2c187fec82c731018ed2d56f08a4a5cbc40c5bfe9ae18c02295bb65e7f605ffc))",
            args: "()",
            flags: ClvmFlags::NO_UNKNOWN_OPS,
            result: None,
            cost: 0,
            err: "unimplemented operator",
        },
        RunProgramTest {
            prg: "(sha256tree (q . 10))",
            args: "()",
            flags: ClvmFlags::NO_UNKNOWN_OPS.union(ClvmFlags::ENABLE_SHA256_TREE),
            result: Some("0xc04b5bb1a5b2eb3e9cd4805420dba5a9d133da5b7adeeafb5474c4adae9faa80"),
            cost: 615,
            err: "",
        },
        RunProgramTest {
            prg: "(sha256tree (q . 10))",
            args: "()",
            flags: ClvmFlags::NO_UNKNOWN_OPS,
            result: None,
            cost: 0,
            err: "unimplemented operator",
        },
    ];

    fn check(res: (NodePtr, &str)) -> NodePtr {
        assert_eq!(res.1, "");
        res.0
    }

    fn run_test_case(t: &RunProgramTest) {
        use crate::chia_dialect::ChiaDialect;
        use crate::test_ops::node_eq;
        let mut allocator = Allocator::new();

        let program = check(parse_exp(&mut allocator, t.prg));
        let args = check(parse_exp(&mut allocator, t.args));
        let expected_result = &t.result.map(|v| check(parse_exp(&mut allocator, v)));

        let dialect = ChiaDialect::new(t.flags.union(ClvmFlags::ENABLE_GC));
        println!("prg: {}", t.prg);
        match run_program(&mut allocator, &dialect, program, args, t.cost) {
            Ok(Reduction(cost, prg_result)) => {
                assert!(node_eq(&allocator, prg_result, expected_result.unwrap()));
                assert_eq!(cost, t.cost);

                // now, run the same program again but with the cost limit 1 too low, to
                // ensure it fails with the correct error
                let expected_cost_exceeded =
                    run_program(&mut allocator, &dialect, program, args, t.cost - 1).unwrap_err();
                assert_eq!(expected_cost_exceeded, EvalErr::CostExceeded);
            }
            Err(err) => {
                println!("FAILED: {err}");
                assert_eq!(err.to_string(), t.err);
                assert!(expected_result.is_none());
            }
        }
    }

    #[test]
    fn test_run_program() {
        for t in TEST_CASES {
            run_test_case(t);
        }
    }

    // Test that with NEW_COST_MODEL, grandfathered-in softfork extensions (0=BLS,
    // 1=Keccak) tolerate a specified cost that doesn't match the actual execution
    // cost. The inner program `(q . 42)` costs QUOTE(20) + NEW_GUARD(500) = 520
    // inside the guard. The outer cost (4 quoted args evaluated) = 81.
    // actual_total = 81 + 520 = 601.
    #[rstest]
    // Extension 0 (BLS): specified cost 200 > actual 160, grandfathered-in
    #[case::ext0_cost_above_new_cost(
        "(softfork (q . 200) (q . 0) (q . (q . 42)) (q . ()))",
        ClvmFlags::NEW_COST_MODEL,
        700,
        Some(601),
        ""
    )]
    // Extension 0, mempool mode
    #[case::ext0_cost_above_new_cost_mempool(
        "(softfork (q . 200) (q . 0) (q . (q . 42)) (q . ()))",
        ClvmFlags::NEW_COST_MODEL.union(ClvmFlags::NO_UNKNOWN_OPS), 700, Some(601), "")]
    // Extension 1 (Keccak): specified cost 200 > actual 160, grandfathered-in
    #[case::ext1_cost_above_new_cost(
        "(softfork (q . 200) (q . 1) (q . (q . 42)) (q . ()))",
        ClvmFlags::NEW_COST_MODEL,
        700,
        Some(601),
        ""
    )]
    // Extension 1, mempool mode
    #[case::ext1_cost_above_new_cost_mempool(
        "(softfork (q . 200) (q . 1) (q . (q . 42)) (q . ()))",
        ClvmFlags::NEW_COST_MODEL.union(ClvmFlags::NO_UNKNOWN_OPS), 700, Some(601), "")]
    // Without NEW_COST_MODEL, the same mismatch on extension 0 fails
    #[case::ext0_cost_above_old_cost(
        "(softfork (q . 200) (q . 0) (q . (q . 42)) (q . ()))",
        ClvmFlags::empty(),
        500,
        None,
        "softfork specified cost mismatch"
    )]
    // Without NEW_COST_MODEL, the same mismatch on extension 1 fails
    #[case::ext1_cost_above_old_cost(
        "(softfork (q . 200) (q . 1) (q . (q . 42)) (q . ()))",
        ClvmFlags::empty(),
        500,
        None,
        "softfork specified cost mismatch"
    )]
    // With NEW_COST_MODEL, exact match still works
    #[case::ext0_exact_match_new_cost(
        "(softfork (q . 160) (q . 0) (q . (q . 42)) (q . ()))",
        ClvmFlags::NEW_COST_MODEL,
        700,
        Some(601),
        ""
    )]
    // With NEW_COST_MODEL, specified cost barely above actual (161 > 160)
    #[case::ext0_cost_barely_above_new_cost(
        "(softfork (q . 161) (q . 0) (q . (q . 42)) (q . ()))",
        ClvmFlags::NEW_COST_MODEL,
        700,
        Some(601),
        ""
    )]
    // With NEW_COST_MODEL, specified cost below actual (100 < 160) also succeeds
    // because cost_exempt skips both the budget limit and cost validation
    #[case::ext0_cost_below_new_cost(
        "(softfork (q . 100) (q . 0) (q . (q . 42)) (q . ()))",
        ClvmFlags::NEW_COST_MODEL,
        700,
        Some(601),
        ""
    )]
    #[case::ext1_cost_below_new_cost(
        "(softfork (q . 100) (q . 1) (q . (q . 42)) (q . ()))",
        ClvmFlags::NEW_COST_MODEL,
        700,
        Some(601),
        ""
    )]
    // Without NEW_COST_MODEL, cost below actual fails because the specified cost
    // IS used as the execution budget inside the guard
    #[case::ext0_cost_below_old_cost(
        "(softfork (q . 100) (q . 0) (q . (q . 42)) (q . ()))",
        ClvmFlags::empty(),
        500,
        None,
        "cost exceeded or below zero"
    )]
    fn test_softfork_new_cost_model_grandfathered(
        #[case] prg: &str,
        #[case] flags: ClvmFlags,
        #[case] budget: Cost,
        #[case] expected_cost: Option<Cost>,
        #[case] err: &str,
    ) {
        use crate::chia_dialect::ChiaDialect;
        use crate::test_ops::node_eq;

        let mut allocator = Allocator::new();
        let program = check(parse_exp(&mut allocator, prg));
        let args = check(parse_exp(&mut allocator, "()"));
        let dialect = ChiaDialect::new(flags.union(ClvmFlags::ENABLE_GC));

        match run_program(&mut allocator, &dialect, program, args, budget) {
            Ok(Reduction(cost, result)) => {
                assert_eq!(cost, expected_cost.expect("expected error but succeeded"));
                assert!(node_eq(&allocator, result, allocator.nil()));
            }
            Err(e) => {
                assert!(expected_cost.is_none(), "expected success but got: {e}");
                assert_eq!(e.to_string(), err);
            }
        }
    }

    // the test cases for this test consists of:
    // prg: the program to run inside the softfork guard
    // cost: the expected cost of the program (the test adds the apply-operator)
    // enabled: the softfork extension number that enables operator in prg
    // hard_fork_flag: the flag that enables the program to be run outside the guard
    // err: the expected error message, empty string means OK
    // The test programs are carefully crafted such that they fail with "clvm raise"
    // when run in consensus mode and the operators are unknown. e.g. (coinid ...)
    // returns NIL in that case, which compares not equal to the coin ID, which
    // raises the exception.
    // This property is relied on for the non-mempool and fork-not-activated cases.
    #[rstest]
    // make sure we can execute the coinid operator under softfork 0
    // this program raises an exception if the computed coin ID matches the
    // expected
    #[case::coinid(
        "(i (= (coinid (q . 0x1234500000000000000000000000000000000000000000000000000000000000) (q . 0x6789abcdef000000000000000000000000000000000000000000000000000000) (q . 123456789)) (q . 0x69bfe81b052bfc6bd7f3fb9167fec61793175b897c16a35827f947d5cc98e4bd)) (q . 0) (q x))",
        (1432, 0, ClvmFlags::empty()),
        "clvm raise")
    ]
    // also test the opposite. This program is the same as above but it raises
    // if the coin ID is a mismatch
    #[case::coinid(
        "(i (= (coinid (q . 0x1234500000000000000000000000000000000000000000000000000000000000) (q . 0x6789abcdef000000000000000000000000000000000000000000000000000000) (q . 123456789)) (q . 0x69bfe81b052bfc6bd7f3fb9167fec61793175b897c16a35827f947d5cc98e4bc)) (q . 0) (q x))",
        (1432, 0, ClvmFlags::empty()),
        ""
    )]
    // modpow
    #[case::modpow(
        "(i (= (modpow (q . 12345) (q . 6789) (q . 44444444444)) (q . 13456191581)) (q . 0) (q x))",
        (18241, 0, ClvmFlags::empty()),
        ""
    )]
    #[case::modpow(
        "(i (= (modpow (q . 12345) (q . 6789) (q . 44444444444)) (q . 13456191582)) (q . 0) (q x))",
        (18241, 0, ClvmFlags::empty()),
        "clvm raise"
    )]
    // mod
    #[case::modulus(
        "(i (= (% (q . 80001) (q . 73)) (q . 66)) (q . 0) (q x))",
        (1564, 0, ClvmFlags::empty()),
        ""
    )]
    #[case::modulus(
        "(i (= (% (q . 80001) (q . 73)) (q . 67)) (q . 0) (q x))",
        (1564, 0, ClvmFlags::empty()),
        "clvm raise"
    )]
    // g1_multiply
    #[case::g1_mul(
        "(i (= (g1_multiply  (q . 0x97f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb) (q . 2)) (q . 0xa572cbea904d67468808c8eb50a9450c9721db309128012543902d0ac358a62ae28f75bb8f1c7c42c39a8c5529bf0f4e)) (q . 0) (q x))",
        (706634, 0, ClvmFlags::empty()),
        ""
    )]
    #[case::g1_mul(
        "(i (= (g1_multiply  (q . 0x97f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb) (q . 2)) (q . 0xa572cbea904d67468808c8eb50a9450c9721db309128012543902d0ac358a62ae28f75bb8f1c7c42c39a8c5529bf0f4f)) (q . 0) (q x))",
        (706634, 0, ClvmFlags::empty()),
        "clvm raise"
    )]
    #[case::g1_neg(
        "(i (= (g1_negate (q . 0xb7f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb)) (q . 0xb7f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb)) (q . 0) (q x))",
        (706634, 0, ClvmFlags::empty()),
        "clvm raise"
    )]
    #[case::g1_neg(
        "(i (= (g1_negate (q . 0xb2f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb)) (q . 0xb7f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb)) (q . 0) (q x))",
        (706634, 0, ClvmFlags::empty()),
        "InvalidOperatorArg: atom is not a G1 point"
    )]
    #[case::g2_add(
        "(i (= (g2_add (q . 0x93e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8) (q . 0x93e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8)) (q . 0xaa4edef9c1ed7f729f520e47730a124fd70662a904ba1074728114d1031e1572c6c886f6b57ec72a6178288c47c335771638533957d540a9d2370f17cc7ed5863bc0b995b8825e0ee1ea1e1e4d00dbae81f14b0bf3611b78c952aacab827a053)) (q . 0) (q x))",
        (3981700, 0, ClvmFlags::empty()),
        ""
    )]
    #[case::g2_add(
        "(i (= (g2_add (q . 0x93e12b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8) (q . 0x93e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8)) (q . 0xaa4edef9c1ed7f729f520e47730a124fd70662a904ba1074728114d1031e1572c6c886f6b57ec72a6178288c47c335771638533957d540a9d2370f17cc7ed5863bc0b995b8825e0ee1ea1e1e4d00dbae81f14b0bf3611b78c952aacab827a053)) (q . 0) (q x))",
        (3981700, 0, ClvmFlags::empty()),
        "InvalidAllocatorArg: atom is not a G2 point"
    )]
    #[case::keccak(
        "(i (= (keccak256 (q . \"foobar\")) (q . 0x38d18acb67d25c8bb9942764b62f18e17054f66a817bd4295423adf9ed98873e)) (q . 0) (q x))",
        (1134, 1, ClvmFlags::ENABLE_KECCAK_OPS_OUTSIDE_GUARD),
        ""
    )]
    #[case::keccak(
        "(i (= (keccak256 (q . \"foobar\")) (q . 0x38d18acb67d25c8bb9942764b62f18e17054f66a817bd4295423adf9ed98873f)) (q . 0) (q x))",
        (1134, 1, ClvmFlags::ENABLE_KECCAK_OPS_OUTSIDE_GUARD),
        "clvm raise"
    )]
    fn test_softfork(
        #[case] prg: &'static str,
        #[case] fields: (u64, u8, ClvmFlags), // cost, enabled, hard_fork_flag
        #[case] err: &'static str,
        #[values(ClvmFlags::empty())] flags: ClvmFlags,
        #[values(false, true)] mempool: bool,
        #[values(0, 1, 2)] test_ext: u8,
    ) {
        let (cost, enabled, hard_fork_flag) = fields;
        let softfork_prg =
            format!("(softfork (q . {cost}) (q . {test_ext}) (q . (a {prg} (q . 0))) (q . 0))");

        let flags = flags
            | if mempool {
                ClvmFlags::NO_UNKNOWN_OPS
            } else {
                ClvmFlags::empty()
            };

        // softfork extensions that are enabled
        #[allow(clippy::match_like_matches_macro)]
        let ext_enabled = match test_ext {
            0 => true, // BLS
            1 => true, // KECCAK
            _ => false,
        };

        println!("mempool: {mempool} ext: {test_ext} flags: {flags:?}");
        let expect_err = match (ext_enabled as u8, (test_ext >= enabled) as u8) {
            // the extension we're running has not been activated, and we're not
            // running an extension that supports the operator
            (0, 0) => {
                if mempool {
                    "unimplemented operator"
                } else {
                    ""
                }
            }
            // the softfork extension hasn't been activated yet. It's a failure in
            // mempool mode but ignored in consensus mode
            (0, 1) => {
                if mempool {
                    "unknown softfork extension"
                } else {
                    ""
                }
            }
            // the extension we're invoking has been enabled, but the operator is
            // not part of this extension. In mempool mode it's an error, in
            // consensus mode the operator is considered unknown, returning
            // NIL/false. This in turn will make the return value test fail, and
            // raise an exception.
            (1, 0) => {
                if mempool {
                    "unimplemented operator"
                } else {
                    "clvm raise"
                }
            }
            // the extension we're running has been activated, and we're running an
            // extension the operator is available in. The program is executed and
            // we get the expected result.
            (1, 1) => err,
            _ => unreachable!(),
        };

        println!("expect: {expect_err} cost: {cost}");
        let t = RunProgramTest {
            prg: softfork_prg.as_str(),
            args: "()",
            flags,
            result: if expect_err.is_empty() {
                Some("()")
            } else {
                None
            },
            cost: cost + 81,
            err: expect_err,
        };

        run_test_case(&t);

        // now test outside the guard (should fail unless hard_fork_flag is set).

        let outside_guard_prg = format!("(a {prg} (q . 0))");

        // without the hard fork flag
        println!("outside guard, no hard fork");
        let t = RunProgramTest {
            prg: outside_guard_prg.as_str(),
            args: "()",
            flags,
            result: if err.is_empty() && hard_fork_flag == ClvmFlags::empty() {
                Some("()")
            } else {
                None
            },
            cost: cost - 140,
            err: if hard_fork_flag == ClvmFlags::empty() {
                err
            } else if mempool {
                "unimplemented operator"
            } else {
                "clvm raise"
            },
        };
        run_test_case(&t);

        // with the hard fork flag
        println!("outside guard, hard fork activated");
        let t = RunProgramTest {
            prg: outside_guard_prg.as_str(),
            args: "()",
            flags: flags | hard_fork_flag,
            result: if err.is_empty() { Some("()") } else { None },
            cost: cost - 140,
            err,
        };
        run_test_case(&t);
    }

    fn build_nested_softfork(depth: usize) -> (String, Cost) {
        let mut program = "(q . 42)".to_string();
        let mut cost: Cost = QUOTE_COST;

        for _ in 0..depth {
            let softfork_param = GUARD_COST + cost;
            program = format!("(softfork (q . {softfork_param}) (q . 0) (q . {program}) (q . ()))");
            cost = OP_COST + 4 * QUOTE_COST + softfork_param;
        }

        (program, cost)
    }

    #[rstest]
    #[case::at_limit_with_flag(20, ClvmFlags::LIMIT_SOFTFORK, "")]
    #[case::over_limit_with_flag(21, ClvmFlags::LIMIT_SOFTFORK, "softfork stack depth exceeded")]
    #[case::over_limit_without_flag(21, ClvmFlags::empty(), "")]
    fn test_limit_softfork_stack(
        #[case] depth: usize,
        #[case] flags: ClvmFlags,
        #[case] err: &str,
    ) {
        use crate::chia_dialect::ChiaDialect;

        let (prg, cost) = build_nested_softfork(depth);
        let mut a = Allocator::new();
        let program = check(parse_exp(&mut a, &prg));
        let args = check(parse_exp(&mut a, "()"));
        let dialect = ChiaDialect::new(flags);
        match run_program(&mut a, &dialect, program, args, cost) {
            Ok(Reduction(actual_cost, _)) => {
                assert_eq!(err, "");
                assert_eq!(actual_cost, cost);
            }
            Err(e) => {
                assert_eq!(e.to_string(), err);
            }
        }
    }

    // Nested softfork tests: validate that cost limits propagate correctly
    // through nested softfork guards.
    //
    // The nested program is:
    //   (softfork (q . C_outer) (q . E_outer) (q . INNER) (q . ()))
    // where INNER is:
    //   (softfork (q . C_inner) (q . E_inner) (q . (q . 42)) (q . ()))
    //
    // Cost breakdown (old cost model, GUARD=140):
    //   outer arg eval: 4*QUOTE(20) + OP_COST(1) = 81
    //   outer guard + eval_pair of inner: GUARD(140) + OP_COST(1) = 141
    //   inner arg eval: 4*QUOTE(20) = 80
    //   inner guard + eval_pair of (q.42): GUARD(140) + QUOTE(20) = 160
    //   Total: 81 + 141 + 80 + 160 = 462
    //
    //   Inner program cost (for inner guard validation): 160
    //   Outer program cost (for outer guard validation): 141 + 80 + 160 = 381
    //
    // With NEW_COST_MODEL (NEW_GUARD=500):
    //   81 + 501 + 80 + 520 = 1182
    #[rstest]
    // Old cost model: nested softfork with correct costs
    #[case::old_nested_correct(
        "(softfork (q . 381) (q . 0) (q . (softfork (q . 160) (q . 0) (q . (q . 42)) (q . ()))) (q . ()))",
        ClvmFlags::empty(),
        462,
        Some(462),
        ""
    )]
    // Old cost model: wrong inner cost (too high). Outer cost must be large
    // enough that the inner specified cost doesn't exceed the remaining budget.
    #[case::old_nested_inner_too_high(
        "(softfork (q . 382) (q . 0) (q . (softfork (q . 161) (q . 0) (q . (q . 42)) (q . ()))) (q . ()))",
        ClvmFlags::empty(),
        10000,
        None,
        "softfork specified cost mismatch"
    )]
    // Old cost model: wrong inner cost (too low, hits budget limit)
    #[case::old_nested_inner_too_low(
        "(softfork (q . 381) (q . 0) (q . (softfork (q . 159) (q . 0) (q . (q . 42)) (q . ()))) (q . ()))",
        ClvmFlags::empty(),
        10000,
        None,
        "cost exceeded or below zero"
    )]
    // Old cost model: wrong outer cost (too high)
    #[case::old_nested_outer_too_high(
        "(softfork (q . 382) (q . 0) (q . (softfork (q . 160) (q . 0) (q . (q . 42)) (q . ()))) (q . ()))",
        ClvmFlags::empty(),
        10000,
        None,
        "softfork specified cost mismatch"
    )]
    // Old cost model: wrong outer cost (too low, hits budget limit)
    #[case::old_nested_outer_too_low(
        "(softfork (q . 380) (q . 0) (q . (softfork (q . 160) (q . 0) (q . (q . 42)) (q . ()))) (q . ()))",
        ClvmFlags::empty(),
        10000,
        None,
        "cost exceeded or below zero"
    )]
    // New cost model: nested PreHardFork softforks, specified costs are
    // irrelevant (cost-exempt). Arbitrary values succeed.
    // With NEW_COST_MODEL, NEW_GUARD_COST=500 applies:
    //   outer arg eval: 81, outer guard+eval_pair: 501, inner args: 80,
    //   inner guard+quote: 520. Total = 1182.
    #[case::new_nested_prehf_arbitrary_costs(
        "(softfork (q . 1) (q . 0) (q . (softfork (q . 1) (q . 0) (q . (q . 42)) (q . ()))) (q . ()))",
        ClvmFlags::NEW_COST_MODEL,
        1300,
        Some(1182),
        ""
    )]
    // New cost model: nested PreHardFork with ext 0 outer, ext 1 inner
    #[case::new_nested_prehf_mixed_ext(
        "(softfork (q . 1) (q . 0) (q . (softfork (q . 1) (q . 1) (q . (q . 42)) (q . ()))) (q . ()))",
        ClvmFlags::NEW_COST_MODEL,
        1300,
        Some(1182),
        ""
    )]
    // New cost model: nested PreHardFork, budget exactly matches actual cost
    #[case::new_nested_prehf_tight_budget(
        "(softfork (q . 1) (q . 0) (q . (softfork (q . 1) (q . 0) (q . (q . 42)) (q . ()))) (q . ()))",
        ClvmFlags::NEW_COST_MODEL,
        1182,
        Some(1182),
        ""
    )]
    // New cost model: nested PreHardFork, budget too tight by 1
    #[case::new_nested_prehf_budget_exceeded(
        "(softfork (q . 1) (q . 0) (q . (softfork (q . 1) (q . 0) (q . (q . 42)) (q . ()))) (q . ()))",
        ClvmFlags::NEW_COST_MODEL,
        1181,
        None,
        "cost exceeded or below zero"
    )]
    // New cost model: PreHardFork outer, unknown inner extension (ext=9).
    // In consensus mode, the unknown inner softfork consumes its specified cost.
    // Total = outer_overhead(81) + outer_guard+eval_pair(501) + inner_args(80) + inner_specified(100) = 762
    #[case::new_nested_prehf_outer_unknown_inner(
        "(softfork (q . 1) (q . 0) (q . (softfork (q . 100) (q . 9) (q x) (q . ()))) (q . ()))",
        ClvmFlags::NEW_COST_MODEL,
        800,
        Some(762),
        ""
    )]
    // Same as above but budget is exactly right
    #[case::new_nested_prehf_outer_unknown_inner_tight(
        "(softfork (q . 1) (q . 0) (q . (softfork (q . 100) (q . 9) (q x) (q . ()))) (q . ()))",
        ClvmFlags::NEW_COST_MODEL,
        762,
        Some(762),
        ""
    )]
    // Same but budget too tight - should fail
    #[case::new_nested_prehf_outer_unknown_inner_exceeded(
        "(softfork (q . 1) (q . 0) (q . (softfork (q . 100) (q . 9) (q x) (q . ()))) (q . ()))",
        ClvmFlags::NEW_COST_MODEL,
        761,
        None,
        "cost exceeded or below zero"
    )]
    // New cost model in mempool: unknown inner extension is rejected
    #[case::new_nested_prehf_outer_unknown_inner_mempool(
        "(softfork (q . 1) (q . 0) (q . (softfork (q . 100) (q . 9) (q x) (q . ()))) (q . ()))",
        ClvmFlags::NEW_COST_MODEL.union(ClvmFlags::NO_UNKNOWN_OPS),
        800,
        None,
        "unknown softfork extension"
    )]
    fn test_nested_softfork(
        #[case] prg: &str,
        #[case] flags: ClvmFlags,
        #[case] budget: Cost,
        #[case] expected_cost: Option<Cost>,
        #[case] err: &str,
    ) {
        use crate::chia_dialect::ChiaDialect;
        use crate::test_ops::node_eq;

        let mut allocator = Allocator::new();
        let program = check(parse_exp(&mut allocator, prg));
        let args = check(parse_exp(&mut allocator, "()"));
        let dialect = ChiaDialect::new(flags.union(ClvmFlags::ENABLE_GC));

        println!("prg: {prg}");
        println!("flags: {flags:?}, budget: {budget}");
        match run_program(&mut allocator, &dialect, program, args, budget) {
            Ok(Reduction(cost, result)) => {
                let exp = expected_cost.expect("expected error but succeeded");
                assert_eq!(cost, exp, "cost mismatch: got {cost}, expected {exp}");
                assert!(node_eq(&allocator, result, allocator.nil()));

                // verify budget - 1 fails with CostExceeded
                let err =
                    run_program(&mut allocator, &dialect, program, args, cost - 1).unwrap_err();
                assert_eq!(err, EvalErr::CostExceeded);
            }
            Err(e) => {
                assert!(
                    expected_cost.is_none(),
                    "expected cost {expected_cost:?} but got error: {e}"
                );
                assert_eq!(e.to_string(), err);
            }
        }
    }

    #[rstest]
    #[case::legacy(ClvmFlags::empty(), 0, 0, 0)]
    #[case::preserved(ClvmFlags::SOFTFORK_ACCOUNTING, 1, 2, 6)]
    fn test_softfork_accounting(
        #[case] flags: ClvmFlags,
        #[case] guard_atoms: usize,
        #[case] guard_pairs: usize,
        #[case] guard_heap_bytes: usize,
    ) {
        use crate::chia_dialect::ChiaDialect;

        let mut a = Allocator::new();
        let program = check(parse_exp(
            &mut a,
            "(softfork (q . 671) (q . 0) (q . (concat (q . 0x010203) (q . 0x040506))) (q . 0))",
        ));
        let nil = a.nil();
        let atoms = a.atom_count();
        let pairs = a.pair_count();
        let heap_bytes = a.heap_size();
        let allocated_atoms = a.allocated_atom_count();
        let allocated_pairs = a.allocated_pair_count();
        let allocated_heap_bytes = a.allocated_heap_size();

        let Reduction(cost, result) =
            run_program(&mut a, &ChiaDialect::new(flags), program, nil, 752).unwrap();

        assert_eq!(cost, 752);
        assert_eq!(result, nil);
        // The evaluator accounts for one max-cost atom and four softfork arguments
        // before entering the guard.
        assert_eq!(a.atom_count(), atoms + 1 + guard_atoms);
        assert_eq!(a.pair_count(), pairs + 4 + guard_pairs);
        assert_eq!(a.heap_size(), heap_bytes + guard_heap_bytes);
        assert_eq!(a.allocated_atom_count(), allocated_atoms);
        assert_eq!(a.allocated_pair_count(), allocated_pairs + 4);
        assert_eq!(a.allocated_heap_size(), allocated_heap_bytes);
    }

    #[cfg(feature = "counters")]
    #[test]
    fn test_counters() {
        use crate::chia_dialect::ChiaDialect;

        let mut a = Allocator::new();

        let program = check(parse_exp(
            &mut a,
            "(a (q 2 2 (c 2 (c 5 (c 11 ())))) (c (q 2 (i (= 11 ()) (q 1 . 1) (q 16 5 (a 2 (c 2 (c 5 (c (- 11 (q . 1)) ())))))) 1) 1))",
        ));
        let args = check(parse_exp(&mut a, "(5033 1000)"));
        let cost = 2546283;

        let (counters, result) = run_program_with_counters(
            &mut a,
            &ChiaDialect::new(ClvmFlags::ENABLE_GC),
            program,
            args,
            cost,
        );

        assert_eq!(counters.val_stack_usage, 3015);
        assert_eq!(counters.env_stack_usage, 1005);
        assert_eq!(counters.op_stack_usage, 6017);
        assert_eq!(counters.allocated_atom_count, 0);
        assert_eq!(counters.atom_count, 2040);
        assert_eq!(counters.allocated_pair_count, 167);
        assert_eq!(counters.pair_count, 22077);
        assert_eq!(counters.heap_size, 4905);

        assert_eq!(result.unwrap().0, cost);
    }

    /// Recursive sum program that costs ~25M — enough to cross many
    /// TIMEOUT_CHECK_INTERVAL boundaries even in release builds (~10ms).
    const EXPENSIVE_PRG: &str = "(a (q 2 2 (c 2 (c 5 (c 11 ())))) (c (q 2 (i (= 11 ()) (q 1 . 1) (q 16 5 (a 2 (c 2 (c 5 (c (- 11 (q . 1)) ())))))) 1) 1))";
    const EXPENSIVE_ARGS: &str = "(5033 10000)";
    const EXPENSIVE_COST: Cost = 25577622;

    #[rstest]
    // A 1µs timeout is far too short for a ~2.5M-cost program.
    #[case::expires_1us(
        EXPENSIVE_PRG,
        EXPENSIVE_ARGS,
        EXPENSIVE_COST,
        Duration::from_micros(1),
        None
    )]
    #[case::expires_zero(EXPENSIVE_PRG, EXPENSIVE_ARGS, EXPENSIVE_COST, Duration::ZERO, None)]
    #[case::completes(
        EXPENSIVE_PRG,
        EXPENSIVE_ARGS,
        EXPENSIVE_COST,
        Duration::from_secs(60),
        Some(EXPENSIVE_COST)
    )]
    // A cheap quote finishes under TIMEOUT_CHECK_INTERVAL, so even a zero
    // timeout must not fire.
    #[case::below_interval("(q . 42)", "()", 1000, Duration::ZERO, Some(20))]
    fn test_timeout(
        #[case] prg: &str,
        #[case] args_str: &str,
        #[case] max_cost: Cost,
        #[case] timeout: Duration,
        #[case] expected_cost: Option<Cost>,
    ) {
        use crate::chia_dialect::ChiaDialect;

        let mut a = Allocator::new();
        let program = check(parse_exp(&mut a, prg));
        let args = check(parse_exp(&mut a, args_str));
        let dialect = ChiaDialect::new(ClvmFlags::ENABLE_GC);

        let result = run_program_with_timeout(&mut a, &dialect, program, args, max_cost, timeout);
        match expected_cost {
            Some(cost) => assert_eq!(result.unwrap().0, cost),
            None => assert_eq!(result.unwrap_err(), EvalErr::Timeout),
        }
    }

    #[test]
    fn test_diagnostics_success_matches_run_program() {
        use crate::chia_dialect::ChiaDialect;
        use crate::test_ops::node_eq;

        let mut allocator = Allocator::new();
        let program = check(parse_exp(&mut allocator, "(+ (q . 20) (q . 30))"));
        let env = allocator.nil();
        let dialect = ChiaDialect::new(ClvmFlags::empty());

        let Reduction(expected_cost, expected_value) =
            run_program(&mut allocator, &dialect, program, env, 10000).unwrap();
        let Reduction(actual_cost, actual_value) =
            run_program_with_diagnostics(&mut allocator, &dialect, program, env, 10000, 10)
                .unwrap();

        assert_eq!(actual_cost, expected_cost);
        assert!(node_eq(&allocator, actual_value, expected_value));
    }

    #[test]
    fn test_diagnostics_preserves_exact_error() {
        use crate::chia_dialect::ChiaDialect;

        let mut allocator = Allocator::new();
        let program = check(parse_exp(&mut allocator, "(a (q . 0x0fffffffff) (q . ()))"));
        let env = allocator.nil();
        let dialect = ChiaDialect::new(ClvmFlags::empty());

        let expected = run_program(&mut allocator, &dialect, program, env, 10000).unwrap_err();
        let failure =
            run_program_with_diagnostics(&mut allocator, &dialect, program, env, 10000, 10)
                .unwrap_err();

        assert_eq!(failure.error, expected);
    }

    #[test]
    fn test_diagnostics_nested_apply_frames() {
        use crate::chia_dialect::ChiaDialect;
        use crate::test_ops::node_eq;

        let mut allocator = Allocator::new();
        let program = check(parse_exp(
            &mut allocator,
            "(a (q . (/ 2 3)) (q . (10 . 0)))",
        ));
        let env = allocator.nil();
        let dialect = ChiaDialect::new(ClvmFlags::empty());

        let failure =
            run_program_with_diagnostics(&mut allocator, &dialect, program, env, 10000, 10)
                .unwrap_err();
        let inner_program = check(parse_exp(&mut allocator, "(/ 2 3)"));
        let inner_env = check(parse_exp(&mut allocator, "(10 . 0)"));

        assert_eq!(failure.error.to_string(), "Division by zero");
        assert_eq!(failure.truncated, 0);
        assert_eq!(failure.frames.len(), 2);
        assert_eq!(
            failure.frames[0],
            EvalFrame {
                program,
                environment: env
            }
        );
        assert!(node_eq(
            &allocator,
            failure.frames[1].program,
            inner_program
        ));
        assert!(node_eq(
            &allocator,
            failure.frames[1].environment,
            inner_env
        ));
    }

    #[test]
    fn test_diagnostics_removes_completed_siblings() {
        use crate::chia_dialect::ChiaDialect;

        let mut allocator = Allocator::new();
        let program = check(parse_exp(&mut allocator, "(+ (> 3 3) (q . 999))"));
        let completed_sibling = check(parse_exp(&mut allocator, "(q . 999)"));
        let env = allocator.nil();
        let dialect = ChiaDialect::new(ClvmFlags::empty());

        let failure =
            run_program_with_diagnostics(&mut allocator, &dialect, program, env, 10000, 10)
                .unwrap_err();

        assert_eq!(failure.error, EvalErr::PathIntoAtom);
        assert!(failure.frames.iter().all(|frame| !crate::test_ops::node_eq(
            &allocator,
            frame.program,
            completed_sibling
        )));
    }

    #[test]
    fn test_diagnostics_retains_newest_frames_when_truncated() {
        use crate::chia_dialect::ChiaDialect;
        use crate::test_ops::node_eq;

        let mut allocator = Allocator::new();
        let program = check(parse_exp(
            &mut allocator,
            "(a (q . (a (q . (> 3 3)) (q . ()))) (q . ()))",
        ));
        let env = allocator.nil();
        let dialect = ChiaDialect::new(ClvmFlags::empty());

        let failure =
            run_program_with_diagnostics(&mut allocator, &dialect, program, env, 10000, 2)
                .unwrap_err();
        let comparison = check(parse_exp(&mut allocator, "(> 3 3)"));
        let failing_path = check(parse_exp(&mut allocator, "3"));

        assert_eq!(failure.error, EvalErr::PathIntoAtom);
        assert_eq!(failure.truncated, 2);
        assert_eq!(failure.frames.len(), 2);
        assert!(node_eq(&allocator, failure.frames[0].program, comparison));
        assert!(node_eq(&allocator, failure.frames[1].program, failing_path));
    }

    #[test]
    fn test_diagnostics_pops_retained_frames_after_omission() {
        use crate::chia_dialect::ChiaDialect;
        use crate::test_ops::node_eq;

        let mut allocator = Allocator::new();
        let program = check(parse_exp(
            &mut allocator,
            "(+ (> 3 3) (a (q . (a (q . 1) (q . ()))) (q . ())))",
        ));
        let env = allocator.nil();
        let dialect = ChiaDialect::new(ClvmFlags::empty());

        let failure =
            run_program_with_diagnostics(&mut allocator, &dialect, program, env, 10000, 2)
                .unwrap_err();
        let comparison = check(parse_exp(&mut allocator, "(> 3 3)"));
        let failing_path = check(parse_exp(&mut allocator, "3"));

        assert_eq!(failure.error, EvalErr::PathIntoAtom);
        assert_eq!(failure.truncated, 1);
        assert_eq!(failure.frames.len(), 2);
        assert!(node_eq(&allocator, failure.frames[0].program, comparison));
        assert!(node_eq(&allocator, failure.frames[1].program, failing_path));
    }

    #[test]
    fn test_diagnostics_restores_ancestors_after_deep_completed_sibling() {
        use crate::chia_dialect::ChiaDialect;

        let mut allocator = Allocator::new();
        let program = check(parse_exp(
            &mut allocator,
            "(+ (> 3 3) (a (q . (a (q . 1) (q . ()))) (q . ())))",
        ));
        let env = allocator.nil();
        let dialect = ChiaDialect::new(ClvmFlags::empty());

        let failure =
            run_program_with_diagnostics(&mut allocator, &dialect, program, env, 10000, 3)
                .unwrap_err();

        assert_eq!(failure.error, EvalErr::PathIntoAtom);
        assert_eq!(failure.truncated, 0);
        assert_eq!(failure.frames.len(), 3);
    }

    #[test]
    fn test_run_program_uses_non_diagnostic_context() {
        use crate::chia_dialect::ChiaDialect;

        let mut allocator = Allocator::new();
        let program = check(parse_exp(&mut allocator, "(q . 42)"));
        let env = allocator.nil();
        let dialect = ChiaDialect::new(ClvmFlags::empty());

        let result = run_program(&mut allocator, &dialect, program, env, 20);
        let expected = check(parse_exp(&mut allocator, "42"));
        assert_eq!(result, Ok(Reduction(20, expected)));
    }
}
