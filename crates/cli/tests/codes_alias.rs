//! The `codes` shorthand must behave exactly like `codesmith`: same output,
//! same exit status. A launcher that dropped arguments or swallowed the exit
//! code would still "work" interactively, so pin the forwarding contract.

use std::process::Command;

#[test]
fn codes_forwards_to_codesmith() {
    let home = tempfile::tempdir().expect("scratch CODESMITH_HOME");
    // (arguments, exit status of `codesmith`): one invocation that succeeds
    // and one that fails (`docotr` is a usage error, see dispatch.rs). On a
    // succeeding one alone both sides exit 0, and a launcher that swallowed
    // the child's status passes.
    for (args, code) in [(["--version"], Some(0)), (["docotr"], Some(2))] {
        let alias = Command::new(env!("CARGO_BIN_EXE_codes"))
            .args(args)
            .env("CODESMITH_HOME", home.path())
            .output()
            .expect("run codes");
        let canonical = Command::new(env!("CARGO_BIN_EXE_codesmith"))
            .args(args)
            .env("CODESMITH_HOME", home.path())
            .output()
            .expect("run codesmith");

        assert_eq!(
            canonical.status.code(),
            code,
            "codesmith {args:?} no longer exits {code:?}: the case would say nothing"
        );
        assert_eq!(
            alias.status.code(),
            canonical.status.code(),
            "codes {args:?}: the exit status must be forwarded"
        );
        assert_eq!(alias.stdout, canonical.stdout, "codes {args:?}: stdout");
        assert_eq!(alias.stderr, canonical.stderr, "codes {args:?}: stderr");
    }
}
