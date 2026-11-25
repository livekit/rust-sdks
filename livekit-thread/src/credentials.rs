// Copyright 2026 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! The tokens of a thread, by who asks for them: the threads service
//! ([`DirectoryTokenSource`]), the agent's text endpoint ([`A2aTokenSource`])
//! and the room of a call (a [`TokenSourceFixed`]). [`ApiKeyTokens`] signs all
//! of them locally with the project's API key and secret, for development
//! until a token service supplies them.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use livekit_protocol::{RoomAgentDispatch, RoomConfiguration};
use livekit_session::Session;
use livekit_token::{
    AccessToken, AccessTokenError, AgentEndpointGrants, AgentGrants, AgentThreadGrants, VideoGrants,
};
use livekit_token_source::{
    TokenSourceConfigurable, TokenSourceError, TokenSourceFetchOptions, TokenSourceFixed,
    TokenSourceResponse, TokenSourceResult,
};
use thiserror::Error;

use crate::directory::ThreadDirectoryOptions;

/// The threads service checks the token when a request starts, so it only has
/// to be valid until then.
const DIRECTORY_TOKEN_TTL: Duration = Duration::from_secs(60);
/// The node checks the token when a request starts, so it only has to be
/// valid until then.
const THREAD_TOKEN_TTL: Duration = Duration::from_secs(10 * 60);
const ROOM_TOKEN_TTL: Duration = Duration::from_secs(60 * 60);

/// A token could not be obtained: the source could not sign it, could not be
/// reached, or refused. The caller cannot react differently to these, so the
/// reason is only text.
#[derive(Debug, Error)]
#[error("{reason}")]
pub(crate) struct TokenError {
    pub reason: String,
}

impl From<AccessTokenError> for TokenError {
    fn from(error: AccessTokenError) -> Self {
        Self { reason: format!("failed to sign the token: {error}") }
    }
}

/// Supplies the tokens for the threads service: listing, creating, reading
/// and deleting the threads of the directory's scope.
#[async_trait]
pub(crate) trait DirectoryTokenSource: Send + Sync {
    /// A token for one operation on the threads service. The service checks
    /// it when the request starts.
    async fn fetch_directory_token(&self) -> Result<String, TokenError>;
}

/// Supplies the tokens for the agent's text endpoint, one thread at a time.
#[async_trait]
pub(crate) trait A2aTokenSource: Send + Sync {
    /// A token that may read and write the thread `thread_id`, and reach the
    /// agent's text endpoint through it. It is used for one turn, so it only
    /// has to be valid until the turn's request starts and its recovery read.
    async fn fetch_thread_token(&self, thread_id: &str) -> Result<String, TokenError>;
}

/// Signs every token locally with the project's API key and secret. It is the
/// [`DirectoryTokenSource`] and the [`A2aTokenSource`] of a directory, and
/// the room tokens of its threads' calls come from
/// [`RoomTokenSource`], which borrows it.
pub(crate) struct ApiKeyTokens {
    api_key: String,
    api_secret: String,
    server_url: String,
    scope: String,
    agent_name: String,
    deployment: Option<String>,
}

impl ApiKeyTokens {
    pub(crate) fn new(
        api_key: &str,
        api_secret: &str,
        server_url: &str,
        options: &ThreadDirectoryOptions,
    ) -> Self {
        Self {
            api_key: api_key.to_owned(),
            api_secret: api_secret.to_owned(),
            server_url: server_url.to_owned(),
            scope: options.scope.clone(),
            agent_name: options.agent_name.clone(),
            deployment: options.deployment.clone(),
        }
    }

    /// A token that joins `room` as the scope's identity and dispatches the
    /// agent into it, with the thread `thread_id` for the agent to continue.
    fn room_token(&self, room: &str, thread_id: &str) -> Result<String, AccessTokenError> {
        let dispatch = RoomAgentDispatch {
            agent_name: self.agent_name.clone(),
            thread_id: thread_id.to_owned(),
            deployment: self.deployment.clone().unwrap_or_default(),
            ..Default::default()
        };
        AccessToken::with_api_key(&self.api_key, &self.api_secret)
            .with_identity(&self.scope)
            .with_ttl(ROOM_TOKEN_TTL)
            .with_grants(VideoGrants {
                room_join: true,
                room: room.to_owned(),
                ..Default::default()
            })
            .with_room_config(RoomConfiguration { agents: vec![dispatch], ..Default::default() })
            .to_jwt()
    }
}

#[async_trait]
impl DirectoryTokenSource for ApiKeyTokens {
    /// Grants every operation on the threads of the project, like the threads
    /// client signs when it holds the key itself.
    async fn fetch_directory_token(&self) -> Result<String, TokenError> {
        Ok(AccessToken::with_api_key(&self.api_key, &self.api_secret)
            .with_ttl(DIRECTORY_TOKEN_TTL)
            .with_agent_grants(AgentGrants { database_admin: true, ..Default::default() })
            .with_agent_thread_grants(AgentThreadGrants {
                all: true,
                list: true,
                create: true,
                write: true,
                read: true,
                delete: true,
                ..Default::default()
            })
            .to_jwt()?)
    }
}

#[async_trait]
impl A2aTokenSource for ApiKeyTokens {
    /// Grants the thread and the endpoints of the agent, and nothing else.
    ///
    /// The server needs both grants: `agentThread` for the thread, and
    /// `agentEndpoint` to reach the agent through it.
    async fn fetch_thread_token(&self, thread_id: &str) -> Result<String, TokenError> {
        Ok(AccessToken::with_api_key(&self.api_key, &self.api_secret)
            .with_identity(&self.scope)
            .with_ttl(THREAD_TOKEN_TTL)
            .with_agent_endpoint_grants(AgentEndpointGrants {
                call: true,
                agent_name: self.agent_name.clone(),
                ..Default::default()
            })
            .with_agent_thread_grants(AgentThreadGrants {
                scope: self.scope.clone(),
                thread_ids: vec![thread_id.to_owned()],
                read: true,
                write: true,
                ..Default::default()
            })
            .to_jwt()?)
    }
}

/// The token source of a thread's session. Every fetch signs a token for a new
/// room, because an agent does not rejoin a room that already existed. The
/// dispatch names the thread in its `thread_id` field, so the agent continues
/// it. Without that field, the session runs in memory and keeps no history.
///
/// It is a [`TokenSourceFixed`] per thread, because that trait has no input
/// for the thread id.
pub(crate) struct RoomTokenSource {
    tokens: Arc<ApiKeyTokens>,
    thread_id: String,
}

impl RoomTokenSource {
    pub(crate) fn new(tokens: Arc<ApiKeyTokens>, thread_id: &str) -> Self {
        Self { tokens, thread_id: thread_id.to_owned() }
    }
}

#[async_trait]
impl TokenSourceFixed for RoomTokenSource {
    async fn fetch(&self) -> TokenSourceResult<TokenSourceResponse> {
        let room = format!("thread-{}-{:08x}", self.thread_id, rand::random::<u32>());
        let participant_token =
            self.tokens.room_token(&room, &self.thread_id).map_err(|error| {
                // Signing is local, but the trait's error has no variant for it.
                TokenSourceError::Server {
                    status: 500,
                    body: format!("failed to sign the room token: {error}"),
                }
            })?;
        Ok(TokenSourceResponse { server_url: self.tokens.server_url.clone(), participant_token })
    }
}

/// Where the room tokens of the threads' sessions come from.
#[derive(Clone)]
pub(crate) enum RoomTokens {
    /// Signed locally, with the thread in the dispatch.
    Local(Arc<ApiKeyTokens>),
    /// Fetched from a token source, which gets the thread in the fetch
    /// options.
    Remote(Arc<dyn TokenSourceConfigurable + Send + Sync>),
}

impl RoomTokens {
    /// The session of the thread `thread_id`.
    pub(crate) fn session(&self, options: &ThreadDirectoryOptions, thread_id: &str) -> Session {
        let session_options = options.session_options.clone();
        match self {
            Self::Local(tokens) => {
                Session::new(RoomTokenSource::new(Arc::clone(tokens), thread_id), session_options)
            }
            Self::Remote(source) => {
                let mut fetch_options = TokenSourceFetchOptions::new()
                    .with_agent_name(&options.agent_name)
                    .with_participant_identity(&options.scope)
                    .with_thread_id(thread_id);
                if let Some(deployment) = options.deployment.as_deref().filter(|d| !d.is_empty()) {
                    fetch_options = fetch_options.with_deployment(deployment);
                }
                Session::with_fetch_options(
                    SharedSource(Arc::clone(source)),
                    fetch_options,
                    session_options,
                )
            }
        }
    }
}

/// Lets sessions share one token source, which a session otherwise owns.
struct SharedSource(Arc<dyn TokenSourceConfigurable + Send + Sync>);

#[async_trait]
impl TokenSourceConfigurable for SharedSource {
    async fn fetch(
        &self,
        options: &TokenSourceFetchOptions,
    ) -> TokenSourceResult<TokenSourceResponse> {
        self.0.fetch(options).await
    }
}

#[cfg(test)]
mod tests {
    use livekit_session::SessionOptions;
    use livekit_token::TokenVerifier;

    use super::*;

    fn tokens() -> ApiKeyTokens {
        let options = ThreadDirectoryOptions {
            agent_name: "dentist".into(),
            endpoint: "chat".into(),
            scope: "user".into(),
            deployment: None,
            session_options: SessionOptions::default(),
        };
        ApiKeyTokens::new("key", "secret", "wss://example.invalid", &options)
    }

    #[tokio::test]
    async fn a2a_token_grants_the_thread_and_the_endpoint() {
        let token = tokens().fetch_thread_token("AT_1").await.unwrap();
        let claims = TokenVerifier::with_api_key("key", "secret").verify(&token).unwrap();

        assert!(claims.agent_thread.read && claims.agent_thread.write);
        assert_eq!(claims.agent_thread.thread_ids, ["AT_1"]);
        assert!(claims.agent_endpoint.allows("dentist", "_"));
        assert!(claims.agent_endpoint.allows("dentist", "dev"));
        assert!(!claims.agent_endpoint.allows("other", "_"));
    }

    #[tokio::test]
    async fn directory_token_grants_every_thread_operation() {
        let token = tokens().fetch_directory_token().await.unwrap();
        let claims = TokenVerifier::with_api_key("key", "secret").verify(&token).unwrap();

        let grants = claims.agent_thread;
        assert!(grants.all && grants.list && grants.create && grants.read);
        assert!(grants.write && grants.delete);
    }

    /// Records the options it is fetched with, then fails.
    struct RecordingSource(Arc<std::sync::Mutex<Option<TokenSourceFetchOptions>>>);

    #[async_trait]
    impl TokenSourceConfigurable for RecordingSource {
        async fn fetch(
            &self,
            options: &TokenSourceFetchOptions,
        ) -> TokenSourceResult<TokenSourceResponse> {
            *self.0.lock().unwrap() = Some(options.clone());
            Err(TokenSourceError::Server { status: 500, body: "test".into() })
        }
    }

    #[tokio::test]
    async fn a_remote_source_gets_the_agent_the_user_and_the_thread() {
        let fetched = Arc::default();
        let source = RoomTokens::Remote(Arc::new(RecordingSource(Arc::clone(&fetched))));
        let options = ThreadDirectoryOptions {
            agent_name: "dentist".into(),
            endpoint: "chat".into(),
            scope: "user".into(),
            deployment: Some("staging".into()),
            session_options: SessionOptions::default().with_platform_audio(false),
        };

        let session = source.session(&options, "AT_1");
        assert!(session.start().await.is_err());

        let expected = TokenSourceFetchOptions::new()
            .with_agent_name("dentist")
            .with_participant_identity("user")
            .with_thread_id("AT_1")
            .with_deployment("staging");
        assert_eq!(fetched.lock().unwrap().take(), Some(expected));
    }

    #[tokio::test]
    async fn room_token_dispatches_the_agent_into_the_thread() {
        let source = RoomTokenSource::new(Arc::new(tokens()), "AT_1");
        let response = source.fetch().await.unwrap();
        let claims = TokenVerifier::with_api_key("key", "secret")
            .verify(&response.participant_token)
            .unwrap();

        assert_eq!(response.server_url, "wss://example.invalid");
        assert_eq!(claims.sub, "user");
        let dispatch = &claims.room_config.expect("room config").agents[0];
        assert_eq!(
            (dispatch.agent_name.as_str(), dispatch.thread_id.as_str()),
            ("dentist", "AT_1")
        );
    }
}
