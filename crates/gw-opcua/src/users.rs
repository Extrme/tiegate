//! Who may log in: a user whose certificate is configured, as long as it is
//! valid. The library's own check lets expired certificates in and asks for a
//! login signature with SHA-1.

use async_trait::async_trait;
use opcua::crypto::{Thumbprint, X509};
use opcua::server::ServerEndpoint;
use opcua::server::authenticator::{AuthManager, UserToken};
use opcua::types::{DateTime, Error, StatusCode, UAString, UserTokenPolicy, UserTokenType};
use tracing::{info, warn};

/// The name the library gives the policy of logins by certificate.
const POLICY_ID: &str = "x509";

pub(crate) struct Users(pub(crate) Vec<X509>);

impl Users {
    fn find(&self, thumbprint: &Thumbprint) -> Option<(usize, &X509)> {
        let mut users = self.0.iter().enumerate();
        users.find(|(_, user)| user.thumbprint() == *thumbprint)
    }
}

#[async_trait]
impl AuthManager for Users {
    /// The library has checked before that the client holds the key.
    async fn authenticate_x509_identity_token(
        &self,
        _endpoint: &ServerEndpoint,
        thumbprint: &Thumbprint,
    ) -> Result<UserToken, Error> {
        let refused = |why| Error::new(StatusCode::BadIdentityTokenRejected, why);
        let Some((number, user)) = self.find(thumbprint) else {
            warn!(
                thumbprint = thumbprint.as_hex_string(),
                "login refused: this user certificate is not configured"
            );
            return Err(refused("unknown user certificate"));
        };
        if user.is_time_valid(&DateTime::now().as_chrono()).is_err() {
            warn!(
                user = number,
                "login refused: the certificate is out of its time"
            );
            return Err(refused("expired user certificate"));
        }
        info!(user = number, "user logged in");
        Ok(UserToken(format!("user{number}")))
    }

    fn user_token_policies(&self, _endpoint: &ServerEndpoint) -> Vec<UserTokenPolicy> {
        vec![UserTokenPolicy {
            policy_id: UAString::from(POLICY_ID),
            token_type: UserTokenType::Certificate,
            issued_token_type: UAString::null(),
            issuer_endpoint_url: UAString::null(),
            // Empty: the login is signed by the policy of the endpoint.
            security_policy_uri: UAString::null(),
        }]
    }
}
