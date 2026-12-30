//! Serving the engine handle's script checks and test runs (#1042): built
//! here, on the loop, from the very launch a `script` call in the session
//! would get ([`graded::launch`]), then run on their own task.

use crate::cancel::TaskCanceller;
use crate::subagent::SpawnGuard;
use crate::tool_runner::Probe;

use super::{graded, LadderCtx};

const SCRIPT_OFF: &str = "the script tool is off in this engine";

pub(in crate::tool_runner) fn serve(ctx: &LadderCtx, spawn_guard: &SpawnGuard, probe: Probe) {
    match probe {
        Probe::Check {
            session,
            source,
            kind,
            reply,
        } => {
            if !ctx.script {
                let _ = reply.send(Err(anyhow::anyhow!(SCRIPT_OFF)));
                return;
            }
            let (dispatcher, launch, taken) = graded::launch(ctx, spawn_guard, &session);
            tokio::spawn(async move {
                let found =
                    crate::script::check_launch(&dispatcher, &launch, &taken, &source, &kind).await;
                let _ = reply.send(Ok(found));
            });
        }
        Probe::Test {
            session,
            test,
            reply,
        } => {
            if !ctx.script {
                let _ = reply.send(Err(anyhow::anyhow!(SCRIPT_OFF)));
                return;
            }
            let (dispatcher, launch, _) = graded::launch(ctx, spawn_guard, &session);
            let handle = tokio::spawn(async move {
                let ran = crate::script::test_run(dispatcher, launch, test).await;
                let _ = reply.send(Ok(ran));
            });
            // A live session's `Stop` (and the executor's shutdown) cancels
            // it like a run; an unknown id registers nothing it never forgets.
            if ctx.holly.is_live(&session) {
                ctx.cancels
                    .register(&session, TaskCanceller::task(handle.abort_handle()));
            }
        }
    }
}
