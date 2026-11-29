// Opt-in builtin loop — the diagnostics-on-write loop shape (omp's
// diagnosticsOnWrite), as a plain llm → tools cycle. The write-time
// feedback is the host's LSP flush, the same seam the builtin loop rides:
// `run_tools` collects diagnostics after a successful edit_file /
// write_file, and the next `llm_request()` flushes them into the
// transcript ahead of its request, so the model reads them on the round
// right after the edit.
// The script authors no `diagnostics` call of its own: a script-authored
// `run_tools` call has no `tool_use` before it, so its result is an orphan
// the wire sanitizer drops (the first version polled `diagnostics` after
// every edit batch — the model never saw it, and the identical call was
// blocked by the loop guard from the third batch).
// Not covered, as under the builtin loop: LSP disabled (nothing is
// collected), apply_patch edits (the executor's flush probes edit_file /
// write_file only), and edits made by spawn_child children (a child turn
// carries no LSP probe).
// Enable (all three keys): [mods] builtin = ["verify-loop"],
// turn_executor = "rhai", [rhai_loop] mod = "verify-loop".

register_loop("main");

fn main() {
    // Locals, not top-level consts: the loop engine calls `main` with a
    // fresh scope, where top-level constants are not visible.
    let max_steps = 24;
    let step = 0;
    while step < max_steps && !cancelled() {
        compact_now();
        let round = llm_request();
        if round.interrupted {
            return;
        }
        if round.tool_uses.len() == 0 {
            return;
        }
        let out = run_tools(round.tool_uses);
        if out.halt != () {
            return;
        }
        step += 1;
    }
}
