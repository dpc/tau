use super::*;

#[test]
fn signal_during_export_prevents_success_and_preserves_prior_failure() {
    let control = ExecControl::new(Duration::ZERO);
    let export = || {
        control.interrupted.store(true, Ordering::Relaxed);
        Ok(())
    };
    assert!(matches!(
        control.finish_with_accounting(Ok(()), export),
        Err(CliError::Exec(ExecError::Interrupted))
    ));
    assert!(matches!(
        control.finish_with_accounting(Err(CliError::Exec(ExecError::Timeout(None))), export),
        Err(CliError::Exec(ExecError::Timeout(None)))
    ));
}
