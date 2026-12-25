//! What Forwarding and Takeover both know about the local endpoint. Its address is `Config::listen`.

/// The name to verify, because API server certificates may not contain the
/// address. Those that kubeadm issues always contain this name.
pub const SERVER_NAME: &str = "kubernetes";
