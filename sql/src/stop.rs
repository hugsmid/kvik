//! When a statement stops before its end: a deadline or a cancelled handle, checked before each batch of every operator
//! and between a scan's native calls (Q-13044, Q-13161).

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use datafusion::arrow::datatypes::SchemaRef;
use datafusion::arrow::record_batch::RecordBatch;
use datafusion::common::tree_node::{Transformed, TransformedResult, TreeNode, TreeNodeRecursion};
use datafusion::error::{DataFusionError, Result};
use datafusion::execution::TaskContext;
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_plan::{
    ChildrenPropertiesMode, DisplayAs, DisplayFormatType, ExecutionPlan, PlanProperties,
    RecordBatchStream, ReplaceChildrenOptions, SendableRecordBatchStream,
};
use futures::Stream;

use crate::SqlError;

/// Stops the statements it was given to ([`crate::Sql::run_with`]), from any thread. Clones are one handle, and a
/// cancelled one stays so.
#[derive(Clone, Debug, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    /// A handle not yet cancelled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Stops every statement run with this handle or a clone of it, those not yet started included.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }
}

/// One statement's reasons to stop; without either it never does.
#[derive(Clone, Debug, Default)]
pub(crate) struct Stop {
    cancel: Option<Cancel>,
    until: Option<Until>,
}

/// What a deadline is read from.
#[derive(Clone, Debug)]
enum Until {
    At(Instant),
    #[cfg(test)]
    Raised(Raised),
}

impl Until {
    fn passed(&self) -> bool {
        match self {
            Until::At(t) => Instant::now() >= *t,
            #[cfg(test)]
            Until::Raised(r) => r.passed(),
        }
    }
}

/// A deadline that passes when a test raises it, not with time.
#[cfg(test)]
#[derive(Clone, Debug, Default)]
pub(crate) struct Raised(Arc<(AtomicBool, std::sync::atomic::AtomicUsize)>);

#[cfg(test)]
impl Raised {
    pub(crate) fn raise(&self) {
        self.0.0.store(true, Ordering::SeqCst);
    }

    /// How often a statement has asked whether it passed.
    pub(crate) fn asked(&self) -> usize {
        self.0.1.load(Ordering::SeqCst)
    }

    pub(crate) fn stop(&self) -> Stop {
        Stop {
            cancel: None,
            until: Some(Until::Raised(self.clone())),
        }
    }

    fn passed(&self) -> bool {
        let raised = self.0.0.load(Ordering::SeqCst);
        self.0.1.fetch_add(1, Ordering::SeqCst);
        raised
    }
}

impl Stop {
    /// The deadline counts from now; one past the clock's range is none.
    pub(crate) fn new(cancel: Option<&Cancel>, deadline: Option<Duration>) -> Self {
        Stop {
            cancel: cancel.cloned(),
            until: deadline
                .and_then(|d| Instant::now().checked_add(d))
                .map(Until::At),
        }
    }

    pub(crate) fn check(&self) -> std::result::Result<(), SqlError> {
        if self
            .cancel
            .as_ref()
            .is_some_and(|c| c.0.load(Ordering::Acquire))
        {
            return Err(SqlError::Cancelled);
        }
        if self.until.as_ref().is_some_and(Until::passed) {
            return Err(SqlError::DeadlinePassed);
        }
        Ok(())
    }

    /// [`Stop::check`] as an engine error; [`SqlError`] takes it back out.
    pub(crate) fn check_engine(&self) -> Result<()> {
        self.check()
            .map_err(|e| DataFusionError::External(Box::new(e)))
    }

    /// `plan` with every operator's output under this check: an operator that polls an input again and again before
    /// its own output, or runs in a task of its own, is stopped at the input. A statement that never stops keeps its
    /// plan.
    pub(crate) fn over(&self, plan: Arc<dyn ExecutionPlan>) -> Result<Arc<dyn ExecutionPlan>> {
        if self.cancel.is_none() && self.until.is_none() {
            return Ok(plan);
        }
        plan.transform_up(|input| {
            Ok(Transformed::yes(Arc::new(StopExec {
                input,
                stop: self.clone(),
            }) as _))
        })
        .data()
    }
}

/// An operator whose stream checks a [`Stop`] before each poll.
#[derive(Debug)]
struct StopExec {
    input: Arc<dyn ExecutionPlan>,
    stop: Stop,
}

impl DisplayAs for StopExec {
    fn fmt_as(&self, _: DisplayFormatType, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StopExec")
    }
}

impl ExecutionPlan for StopExec {
    fn name(&self) -> &str {
        "StopExec"
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        self.input.properties()
    }

    fn maintains_input_order(&self) -> Vec<bool> {
        vec![true]
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        vec![&self.input]
    }

    fn apply_expressions(
        &self,
        _: &mut dyn FnMut(&Arc<dyn PhysicalExpr>) -> Result<TreeNodeRecursion>,
    ) -> Result<TreeNodeRecursion> {
        Ok(TreeNodeRecursion::Continue)
    }

    fn replace_children(
        self: Arc<Self>,
        mut children: Vec<Arc<dyn ExecutionPlan>>,
        _: ReplaceChildrenOptions,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(StopExec {
            input: children.swap_remove(0),
            stop: self.stop.clone(),
        }))
    }

    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let options = ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute);
        self.replace_children(children, options)
    }

    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> Result<SendableRecordBatchStream> {
        self.stop.check_engine()?;
        Ok(Box::pin(StopStream {
            input: self.input.execute(partition, context)?,
            stop: self.stop.clone(),
        }))
    }
}

struct StopStream {
    input: SendableRecordBatchStream,
    stop: Stop,
}

impl Stream for StopStream {
    type Item = Result<RecordBatch>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Err(e) = self.stop.check_engine() {
            return Poll::Ready(Some(Err(e)));
        }
        self.input.as_mut().poll_next(cx)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.input.size_hint()
    }
}

impl RecordBatchStream for StopStream {
    fn schema(&self) -> SchemaRef {
        self.input.schema()
    }
}

#[cfg(test)]
#[path = "stop_tests.rs"]
mod tests;
