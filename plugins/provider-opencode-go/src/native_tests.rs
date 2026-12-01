use nacho_kernel::KernelError;

use crate::native::host_error;

#[test]
fn plugin_faults_keep_their_code_and_message() {
    let error = host_error(KernelError::plugin("http_429", "Rate limited (HTTP 429)"));
    assert_eq!(error.code, "http_429");
    assert_eq!(error.message, "Rate limited (HTTP 429)");
}

#[test]
fn other_kernel_errors_stay_kernel_errors() {
    let error = host_error(KernelError::Serialization("bad json".to_owned()));
    assert_eq!(error.code, "kernel");
    assert!(error.message.contains("bad json"));
}
