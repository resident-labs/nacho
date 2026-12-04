use nacho_sdk::PluginError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    pub code: String,
    pub message: String,
}

impl Fault {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl From<PluginError> for Fault {
    fn from(error: PluginError) -> Self {
        Self::new(error.code, error.message)
    }
}

impl From<Fault> for PluginError {
    fn from(fault: Fault) -> Self {
        Self::new(fault.code, fault.message)
    }
}

impl From<serde_json::Error> for Fault {
    fn from(error: serde_json::Error) -> Self {
        Self::new("codec", error.to_string())
    }
}

#[cfg(feature = "native")]
impl From<nacho_kernel::KernelError> for Fault {
    fn from(error: nacho_kernel::KernelError) -> Self {
        match error {
            nacho_kernel::KernelError::Plugin { code, message } => Self::new(code, message),
            other => Self::new("kernel", other.to_string()),
        }
    }
}

#[cfg(feature = "native")]
impl From<Fault> for nacho_kernel::KernelError {
    fn from(fault: Fault) -> Self {
        Self::plugin(fault.code, fault.message)
    }
}