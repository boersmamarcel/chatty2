use super::*;

/// Is this conversation kept on the user's Hive account, and if so, where do
/// its turns run (AGE-2088, plan D1)?
///
/// Two questions that `ConversationMode` used to answer with one enum:
///
/// * **sync** — [`LocalOnly`](Self::LocalOnly) never leaves the machine;
///   [`Synced`](Self::Synced) means the server holds the canonical copy and
///   this device keeps a cache of it (D3).
/// * **placement** — only a synced conversation has one: where its turns run
///   right now ([`Placement`]). Nesting it inside `Synced` is what makes "a
///   local-only conversation running in the cloud" unrepresentable.
///
/// Syncing alone never runs anything remotely; "send to the cloud" changes
/// the placement, not the sync.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ConversationSync {
    /// Never leaves this machine. The default, and what every row written
    /// before sync existed loads as.
    #[default]
    LocalOnly,
    /// Kept on the server; this device holds a cache.
    Synced(SyncedConversation),
}

/// A synced conversation's address on the server and how current this
/// device's copy of it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncedConversation {
    /// Base URL of the server, without a trailing slash. One per account once
    /// the Hive URL is unified (D5); carried per conversation until then,
    /// because the move dialog still names a server per move.
    pub server_url: String,
    /// The conversation's id *on that server*, which need not be the local id.
    pub remote_id: String,
    /// The server version this device's copy of the *history* is at. A newer
    /// version in the server's list marks the detail stale; it is replaced
    /// when the detail is fetched again. `0` means none was fetched yet.
    pub version: u64,
    /// Where turns run.
    pub placement: Placement,
    /// When (unix ms) this device last brought its copy of the history in
    /// line with the server; `None` while the cached detail is stale or was
    /// never fetched.
    pub last_synced_at: Option<i64>,
}

/// Where a synced conversation's turns run right now (D1).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Placement {
    /// In-process on the named device, with its local models and workspace.
    Device { device_id: String },
    /// On chatty-server; every device is a viewer and composer.
    Cloud {
        /// The model the server reported for the conversation (AGE-849),
        /// shown in the composer in place of the local pick. `None` when the
        /// server named none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_id: Option<String>,
    },
}

/// The `sync` column's JSON: the synced conversation's address. The version,
/// placement and sync time have columns of their own.
#[derive(Serialize, Deserialize)]
struct SyncColumn {
    server_url: String,
    remote_id: String,
}

impl ConversationSync {
    /// A conversation whose turns run on `server_url` as `remote_id`: what a
    /// move online produces.
    pub fn cloud(
        server_url: impl Into<String>,
        remote_id: impl Into<String>,
        model_id: Option<String>,
    ) -> Self {
        ConversationSync::Synced(SyncedConversation {
            server_url: server_url.into().trim_end_matches('/').to_string(),
            remote_id: remote_id.into(),
            version: 0,
            placement: Placement::Cloud { model_id },
            last_synced_at: None,
        })
    }

    /// The synced half, if any.
    pub fn synced(&self) -> Option<&SyncedConversation> {
        match self {
            ConversationSync::LocalOnly => None,
            ConversationSync::Synced(synced) => Some(synced),
        }
    }

    /// Where turns run; `None` for a local-only conversation, whose turns
    /// always run here.
    pub fn placement(&self) -> Option<&Placement> {
        self.synced().map(|synced| &synced.placement)
    }

    /// The server this conversation's turns run on, when its placement is
    /// [`Cloud`](Placement::Cloud): `(server_url, remote_id)`.
    pub fn cloud_on(&self) -> Option<(&str, &str)> {
        match self.synced() {
            Some(SyncedConversation {
                server_url,
                remote_id,
                placement: Placement::Cloud { .. },
                ..
            }) => Some((server_url.as_str(), remote_id.as_str())),
            _ => None,
        }
    }

    /// Do this conversation's turns run on a server?
    pub fn runs_in_cloud(&self) -> bool {
        self.cloud_on().is_some()
    }

    /// What the composer's model chip says while turns run in the cloud: the
    /// server's model as a person reads it ("Claude Sonnet 5.5"), or
    /// "Default cloud model" when it reported none. `None` when turns run
    /// here, whose chip is the local picker (AGE-849).
    pub fn cloud_model_label(&self) -> Option<String> {
        match self.placement() {
            Some(Placement::Cloud { model_id }) => Some(
                model_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|model| !model.is_empty())
                    .map(readable_model_name)
                    .unwrap_or_else(|| "Default cloud model".to_string()),
            ),
            _ => None,
        }
    }

    /// Read the four sync columns of a row. All `NULL` is
    /// [`LocalOnly`](Self::LocalOnly), which is what a row that never synced
    /// holds, so it keeps exactly the bytes it had. A `sync` column that does
    /// not parse is treated the same way: refusing to load a conversation
    /// over it would lose its history. A synced row with no readable
    /// placement is taken to run in the cloud, the only placement a row could
    /// have before devices held one.
    pub fn from_columns(
        sync: Option<&str>,
        placement: Option<&str>,
        remote_version: Option<i64>,
        last_synced_at: Option<i64>,
    ) -> Self {
        let Some(column) = sync.and_then(|json| serde_json::from_str::<SyncColumn>(json).ok())
        else {
            return ConversationSync::LocalOnly;
        };
        let placement = placement
            .and_then(|json| serde_json::from_str::<Placement>(json).ok())
            .unwrap_or(Placement::Cloud { model_id: None });
        ConversationSync::Synced(SyncedConversation {
            server_url: column.server_url,
            remote_id: column.remote_id,
            version: remote_version.unwrap_or(0).max(0) as u64,
            placement,
            last_synced_at,
        })
    }

    /// The four sync columns for a row: all `None` for a local-only one.
    pub fn to_columns(&self) -> SyncColumns {
        match self {
            ConversationSync::LocalOnly => SyncColumns::default(),
            ConversationSync::Synced(synced) => SyncColumns {
                sync: serde_json::to_string(&SyncColumn {
                    server_url: synced.server_url.clone(),
                    remote_id: synced.remote_id.clone(),
                })
                .ok(),
                placement: serde_json::to_string(&synced.placement).ok(),
                remote_version: Some(synced.version.min(i64::MAX as u64) as i64),
                last_synced_at: synced.last_synced_at,
            },
        }
    }

    /// Read the sync columns off a repository row.
    pub fn of_data(data: &ConversationData) -> Self {
        Self::from_columns(
            data.sync.as_deref(),
            data.placement.as_deref(),
            data.remote_version,
            data.last_synced_at,
        )
    }
}

/// The persisted form of a [`ConversationSync`], one field per column.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncColumns {
    pub sync: Option<String>,
    pub placement: Option<String>,
    pub remote_version: Option<i64>,
    pub last_synced_at: Option<i64>,
}
