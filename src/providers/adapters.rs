/// Scaffold for Microsoft 365 / Exchange. The intended flow is OAuth 2.0 PKCE
/// followed by Microsoft Graph Mail and Calendar endpoints. EWS can be added
/// behind the same traits for older Exchange installations.
#[derive(Clone, Debug, Default)]
#[allow(dead_code)]
pub struct GraphProvider {
    pub client_id: Option<String>,
    pub tenant_id: Option<String>,
    pub redirect_uri: Option<String>,
}
