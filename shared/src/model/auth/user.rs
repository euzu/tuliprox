use super::{
    super::user_id::UserId,
    permission::PermissionSet,
    role::{role_names, Role, RoleSet},
};
use zeroize::Zeroize;

pub const TOKEN_NO_AUTH: &str = "authorized";

/// Why a sign-in with correct credentials is refused because of the account state.
/// The token endpoints send it as the `error` of a 403 response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum_macros::AsRefStr, strum_macros::EnumString)]
#[strum(serialize_all = "snake_case")]
pub enum SignInDenyReason {
    AccountExpired,
    AccountDisabled,
    AccountBanned,
    AccountInactive,
    AccountUnavailable,
}

/// Current permission schema version. Bump this constant when the
/// `Permission` enum or the permission bit layout changes. Tokens
/// issued before a bump fail closed at the validator with a stable
/// "token refresh required" response so clients re-authenticate
/// before the new permission bits can leak through: an old token's bits
/// would otherwise be read against the new layout.
///
/// The layout this version stands for is pinned in the permission bit table
/// test, next to the expected value of this constant.
pub const CURRENT_PERMISSION_SCHEMA_VERSION: u16 = 6;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Claims {
    pub username: String,
    pub iss: String,
    pub iat: i64,
    pub exp: i64,
    /// A bitset on the inside, the legacy `["ADMIN"]` string array on the
    /// wire. See [`role_names`].
    #[serde(default, with = "role_names")]
    pub roles: RoleSet,
    #[serde(default)]
    pub permissions: PermissionSet,
    #[serde(default)]
    pub pwd_version: u32,
    /// Stable subject identifier for the principal. Legacy tokens may omit
    /// this field and are rejected by the validators. Built-in admin tokens carry the reserved
    /// `builtin:admin` subject; web/API tokens carry the
    /// registry-allocated `UserId`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_id: Option<UserId>,
    /// Version of the permission schema at token issuance. Tokens
    /// carrying a value below
    /// [`CURRENT_PERMISSION_SCHEMA_VERSION`] are rejected with a
    /// token-refresh-required response.
    #[serde(default)]
    pub permission_schema_version: u16,
    /// The administrator who opened the web player as this user. `pwd_version` is then the one of the
    /// administrator, and the token ends with their account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opened_by: Option<Opener>,
}

/// The sign-in a web player of another user was opened from.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Opener {
    pub username: String,
    /// When the token of the administrator was issued. A renewed player keeps it, so it stays exactly as revocable as
    /// the sign-in it came from.
    pub iat: i64,
}

impl Claims {
    /// `true` when the principal carries the administrator role.
    ///
    /// This used to be open-coded at six call sites, five comparing role
    /// strings with `==` and one with `eq_ignore_ascii_case`. One of those
    /// six was therefore answering a different question from the other five.
    #[inline]
    pub fn is_admin(&self) -> bool { self.roles.contains(Role::Admin) }

    /// `true` when the principal is a proxy API user rather than a web user.
    #[inline]
    pub fn is_api_user(&self) -> bool { self.roles.contains(Role::ApiUser) }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WebUiUserDto {
    pub username: String,
    pub groups: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RbacGroupDto {
    pub name: String,
    pub permissions: Vec<String>,
    pub builtin: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UserCredential {
    pub username: String,
    pub password: String,
}

impl UserCredential {
    pub fn zeroize(&mut self) { self.password.zeroize(); }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Eq, PartialEq, Default)]
pub struct TokenResponse {
    pub token: String,
    pub username: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::auth::{permission::Permission, role::ROLE_ADMIN};

    #[test]
    fn test_claims_deserialize_without_permissions_and_pwd_version() {
        // Simulate an old JWT payload that doesn't have permissions or pwd_version
        let json = r#"{
            "username": "admin",
            "iss": "tuliprox",
            "iat": 1000000,
            "exp": 2000000,
            "roles": ["admin"]
        }"#;
        let claims: Claims = serde_json::from_str(json).expect("deserialize failed");
        assert_eq!(claims.username, "admin");
        // "admin" parses case-insensitively into the Admin bit.
        assert!(claims.is_admin());
        assert_eq!(claims.roles.names(), vec![ROLE_ADMIN]);
        assert!(claims.permissions.is_empty());
        assert_eq!(claims.pwd_version, 0);
    }

    #[test]
    fn test_claims_deserialize_with_permissions_and_pwd_version() {
        let json = r#"{
            "username": "alice",
            "iss": "tuliprox",
            "iat": 1000000,
            "exp": 2000000,
            "roles": ["user"],
            "permissions": 5,
            "pwd_version": 42
        }"#;
        let claims: Claims = serde_json::from_str(json).expect("deserialize failed");
        assert_eq!(claims.username, "alice");
        assert_eq!(claims.permissions.0, 5);
        assert_eq!(claims.pwd_version, 42);
        // Old-format tokens carry no subject_id or schema version; the
        // validators must reject them at the boundary.
        assert!(claims.subject_id.is_none());
        assert_eq!(claims.permission_schema_version, 0);
    }

    #[test]
    fn test_claims_serde_roundtrip() {
        let claims = Claims {
            username: "bob".to_string(),
            iss: "test".to_string(),
            iat: 100,
            exp: 200,
            roles: RoleSet::ADMIN,
            permissions: Permission::ConfigRead | Permission::SourceRead,
            pwd_version: 99,
            subject_id: Some(UserId::from("web:bob-uuid")),
            permission_schema_version: CURRENT_PERMISSION_SCHEMA_VERSION,
            opened_by: None,
        };
        let json = serde_json::to_string(&claims).expect("serialize failed");
        let deserialized: Claims = serde_json::from_str(&json).expect("deserialize failed");
        assert_eq!(deserialized.username, "bob");
        assert_eq!(deserialized.roles, claims.roles);
        assert_eq!(deserialized.permissions, claims.permissions);
        assert_eq!(deserialized.pwd_version, 99);
        assert_eq!(deserialized.subject_id, claims.subject_id);
        assert_eq!(deserialized.permission_schema_version, CURRENT_PERMISSION_SCHEMA_VERSION);
    }

    #[test]
    fn test_claims_subject_id_is_optional_in_json() {
        // Backward compat: an old payload without `subject_id` or
        // `permission_schema_version` deserializes without error and
        // carries the default values. The validator is the gate.
        let json = r#"{
            "username": "carol",
            "iss": "tuliprox",
            "iat": 1,
            "exp": 2,
            "roles": []
        }"#;
        let claims: Claims = serde_json::from_str(json).expect("deserialize");
        assert!(claims.subject_id.is_none());
        assert_eq!(claims.permission_schema_version, 0);
    }

    #[test]
    fn test_claims_serialize_skips_none_subject_id() {
        // A web token without a subject_id is unusual but allowed for
        // backward compat. The serialization must not emit a key
        // for `null` — it would mislead clients about the principal.
        let claims = Claims {
            username: "anon".to_string(),
            iss: "tuliprox".to_string(),
            iat: 1,
            exp: 2,
            roles: RoleSet::new(),
            permissions: PermissionSet::new(),
            pwd_version: 0,
            subject_id: None,
            permission_schema_version: CURRENT_PERMISSION_SCHEMA_VERSION,
            opened_by: None,
        };
        let json = serde_json::to_string(&claims).expect("serialize");
        assert!(!json.contains("subject_id"), "no subject_id key in: {json}");
    }
}
