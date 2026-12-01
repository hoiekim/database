//! TLS for a connection over TCP: how the server is known to be the
//! server.
//!
//! A client that asks for TLS always verifies whom it reached. There is
//! no setting that encrypts without verifying, and none that falls back
//! to an open connection: either would let whoever sits between the two
//! hosts read the password, which is what TLS is asked for to prevent.

//!
//! The settings are always here, so that a URL means the same to every
//! build. The connecting is in `connector.rs`, and is built only with
//! the `tls` feature: a client built without it refuses a configuration
//! that asks for TLS, and never talks in the clear in its place.

use std::path::PathBuf;

/// How a client that connects over TLS knows the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tls {
    /// Whose word is taken for the server's certificate.
    pub trust: Trust,
    /// The name the certificate must be for. `None` for the host the
    /// client connects to; set when that is not a name the certificate
    /// carries (an address, or a name that only resolves inside a
    /// container network).
    pub name: Option<String>,
}

/// Whose word is taken for the server's certificate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trust {
    /// The certificate authorities this system trusts: the file named by
    /// `SSL_CERT_FILE`, or the first of the usual places that exists
    /// (see `SYSTEM_BUNDLES`).
    System,
    /// The authorities in this file of PEM certificates, and no other.
    Authority(PathBuf),
    /// The server must present exactly the first certificate of this
    /// PEM file. Nobody else's word is taken, and the certificate's
    /// name and dates are not looked at: holding the file is knowing the
    /// server. This is how the server's own commands know it, from the
    /// file it was started with.
    Certificate(PathBuf),
}

impl Tls {
    /// Verified against the system's certificate authorities.
    pub fn system() -> Tls {
        Tls { trust: Trust::System, name: None }
    }

    /// Verified against the authorities in a PEM file.
    pub fn authority(path: impl Into<PathBuf>) -> Tls {
        Tls { trust: Trust::Authority(path.into()), name: None }
    }

    /// Verified by being exactly the certificate in a PEM file.
    pub fn certificate(path: impl Into<PathBuf>) -> Tls {
        Tls { trust: Trust::Certificate(path.into()), name: None }
    }

    /// The name the server's certificate must be for, where it is not
    /// the host connected to.
    pub fn name(mut self, name: &str) -> Tls {
        self.name = Some(name.to_string());
        self
    }
}
