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

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use livekit::prelude::ParticipantIdentity;
use livekit_api::services::threads::ThreadClient;
use livekit_protocol::agent::agent_thread::{self, CreateRequest, GetItemsRequest, ListRequest};
use livekit_protocol::agent::chat_context::chat_item;
use livekit_protocol::agent::chat_message::chat_content::Payload;
use livekit_protocol::agent::ChatRole;
use livekit_session::{MessageOrigin, Session, SessionOptions};
use livekit_token_source::TokenSourceConfigurable;

use crate::credentials::{A2aTokenSource, ApiKeyTokens, DirectoryTokenSource, RoomTokens};
use crate::error::DirectoryError;
use crate::feed::Update;
use crate::thread::Thread;

const PAGE_SIZE: i32 = 100;
/// The deployment segment of an endpoint URL for an agent that registered
/// without a deployment name, such as one shipped with `lk agent deploy`.
const NO_DEPLOYMENT: &str = "_";
/// The name LiveKit Cloud shows for an agent deployed without a deployment
/// name; its endpoint is at [`NO_DEPLOYMENT`].
const PRODUCTION: &str = "production";

/// Where the threads of a [`ThreadDirectory`] live and who owns them.
#[derive(Clone, Debug)]
pub struct ThreadDirectoryOptions {
    /// The agent, as it is registered with `agent_name`.
    pub agent_name: String,
    /// The agent's text endpoint that messages go to. It must be public.
    pub endpoint: String,
    /// The owner of the threads, usually the user's identity. Threads are
    /// listed and created in this scope, and it is the user's identity in a
    /// call.
    pub scope: String,
    /// The agent deployment: the worker's `LIVEKIT_AGENT_DEPLOYMENT`. `None`
    /// reaches a worker that registered without a deployment name, such as
    /// one shipped with `lk agent deploy`. An empty name and `production`
    /// mean the same as `None`.
    pub deployment: Option<String>,
}

impl ThreadDirectoryOptions {
    /// The named deployment to reach, `None` for a worker without one.
    pub(crate) fn named_deployment(&self) -> Option<&str> {
        self.deployment.as_deref().filter(|name| !name.is_empty() && *name != PRODUCTION)
    }
}

/// The platform's record of a thread, as [`ThreadDirectory::list`] and
/// [`ThreadDirectory::get`] return it and [`Thread::info`] keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ThreadInfo {
    /// The thread id (`AT_...`), for [`ThreadDirectory::open`].
    pub id: String,
    /// The `title` attribute, if the thread has one. A title is a
    /// convention on the attributes, not a field of the platform's record:
    /// the application sets it, from its backend or its agent, under the
    /// key `title`. The client does not set attributes.
    pub title: Option<String>,
    /// When the thread was last active.
    pub last_active: Option<SystemTime>,
    /// The thread's attributes, as the application set them.
    pub attributes: HashMap<String, String>,
}

impl From<agent_thread::Thread> for ThreadInfo {
    fn from(thread: agent_thread::Thread) -> Self {
        Self {
            title: thread.attributes.get("title").cloned(),
            last_active: thread.last_active.and_then(|t| timestamp(t.seconds, t.nanos)),
            attributes: thread.attributes,
            id: thread.thread_id,
        }
    }
}

/// Where a page of [`ThreadDirectory::list`] starts: the
/// [`next`](ThreadPage::next) of the page before it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageToken(String);

/// One page of [`ThreadDirectory::list`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ThreadPage {
    /// The threads of the page, newest first.
    pub threads: Vec<ThreadInfo>,
    /// Where the next page starts, or `None` on the last page.
    pub next: Option<PageToken>,
}

impl From<agent_thread::ListResponse> for ThreadPage {
    fn from(response: agent_thread::ListResponse) -> Self {
        Self {
            threads: response.threads.into_iter().map(ThreadInfo::from).collect(),
            next: (!response.next_page_token.is_empty())
                .then_some(PageToken(response.next_page_token)),
        }
    }
}

/// Lists, creates and opens the threads of one scope on one agent endpoint.
///
/// Handles are cheap to clone and share one directory.
#[derive(Clone)]
pub struct ThreadDirectory {
    pub(crate) inner: Arc<Directory>,
}

/// Changes the [`SessionOptions`] of a thread's session, after the thread set
/// its token source.
type ConfigureSession = Arc<dyn Fn(SessionOptions) -> SessionOptions + Send + Sync>;

#[derive(Clone)]
pub(crate) struct Directory {
    pub(crate) options: ThreadDirectoryOptions,
    server_url: String,
    /// The JSON-RPC URL of the text endpoint.
    pub(crate) endpoint_url: String,
    directory_tokens: Arc<dyn DirectoryTokenSource>,
    pub(crate) a2a_tokens: Arc<dyn A2aTokenSource>,
    room_tokens: RoomTokens,
    configure_session: Option<ConfigureSession>,
}

impl Directory {
    /// A new session for the thread `thread_id`.
    pub(crate) fn session(&self, thread_id: &str) -> Session {
        let options = self.room_tokens.session_options(&self.options, thread_id);
        let options = match &self.configure_session {
            Some(configure) => configure(options),
            None => options,
        };
        Session::new(options)
    }

    /// A threads service client for one operation, with a token that is fresh
    /// when the operation starts.
    ///
    /// The client is built per operation, because the service's client takes
    /// a fixed token. That costs a connection per operation.
    async fn threads(&self) -> Result<ThreadClient, DirectoryError> {
        let token = self.directory_tokens.fetch_directory_token().await?;
        Ok(ThreadClient::with_token(&self.server_url, &token))
    }
}

impl ThreadDirectory {
    /// Creates a directory that signs every token locally with the project's
    /// API key and secret.
    ///
    /// **For development only:** the API key and secret give full access to
    /// the project, so they must not be shipped in an app.
    ///
    /// `server_url` is the project URL, e.g. `wss://my-project.livekit.cloud`.
    pub fn with_api_key(
        server_url: &str,
        api_key: &str,
        api_secret: &str,
        options: ThreadDirectoryOptions,
    ) -> Self {
        let endpoint_url = endpoint_url(server_url, &options);
        let tokens = Arc::new(ApiKeyTokens::new(api_key, api_secret, server_url, &options));
        Self {
            inner: Arc::new(Directory {
                server_url: server_url.to_owned(),
                endpoint_url,
                options,
                directory_tokens: tokens.clone(),
                a2a_tokens: tokens.clone(),
                room_tokens: RoomTokens::Local(tokens),
                configure_session: None,
            }),
        }
    }

    /// Fetches the room tokens of the threads' sessions from `token_source`
    /// instead of signing them locally. Directory and text tokens are still
    /// signed locally.
    ///
    /// Every session start fetches with the agent's name, the scope as the
    /// participant identity, the deployment if set, and the thread's id
    /// ([`TokenSourceFetchOptions::with_thread_id`]), which the token server
    /// puts in the agent dispatch. Pass the source itself, not one wrapped in
    /// [`cached`](TokenSourceConfigurable::cached): every start joins a new
    /// room.
    ///
    /// Applies to threads created or opened afterwards.
    ///
    /// [`TokenSourceFetchOptions::with_thread_id`]: livekit_token_source::TokenSourceFetchOptions::with_thread_id
    pub fn with_room_token_source(
        self,
        token_source: impl TokenSourceConfigurable + Send + Sync + 'static,
    ) -> Self {
        let mut directory = (*self.inner).clone();
        directory.room_tokens = RoomTokens::Remote(Arc::new(token_source));
        Self { inner: Arc::new(directory) }
    }

    /// Changes the options of every thread's [`Session`], such as whether it
    /// uses the platform's audio devices. `configure` gets the options with
    /// the thread's token source already set, and its result creates the
    /// session. A later call replaces `configure`.
    ///
    /// Applies to threads created or opened afterwards.
    ///
    /// ```no_run
    /// # use livekit_thread::{ThreadDirectory, ThreadDirectoryOptions};
    /// # fn run(options: ThreadDirectoryOptions) {
    /// let directory = ThreadDirectory::with_api_key("wss://example", "key", "secret", options)
    ///     .with_session_options(|options| options.with_platform_audio(false));
    /// # }
    /// ```
    pub fn with_session_options(
        self,
        configure: impl Fn(SessionOptions) -> SessionOptions + Send + Sync + 'static,
    ) -> Self {
        let mut directory = (*self.inner).clone();
        directory.configure_session = Some(Arc::new(configure));
        Self { inner: Arc::new(directory) }
    }

    /// The options the directory was created with.
    pub fn options(&self) -> &ThreadDirectoryOptions {
        &self.inner.options
    }

    /// One page of the threads of the scope, newest first: the first page
    /// for `None`, or the page that starts at `after`.
    ///
    /// ```no_run
    /// # use livekit_thread::ThreadDirectory;
    /// # async fn run(directory: ThreadDirectory) -> Result<(), Box<dyn std::error::Error>> {
    /// let mut next = None;
    /// loop {
    ///     let page = directory.list(next.as_ref()).await?;
    ///     for thread in &page.threads {
    ///         println!("{} {}", thread.id, thread.title.as_deref().unwrap_or("(untitled)"));
    ///     }
    ///     next = page.next;
    ///     if next.is_none() {
    ///         break;
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn list(&self, after: Option<&PageToken>) -> Result<ThreadPage, DirectoryError> {
        let request = ListRequest {
            scope: self.inner.options.scope.clone(),
            page_token: after.map(|token| token.0.clone()).unwrap_or_default(),
            limit: PAGE_SIZE,
        };
        Ok(self.inner.threads().await?.list(request).await?.into())
    }

    /// The current record of the thread `thread_id`, e.g. to refresh one
    /// entry of a list after a turn.
    pub async fn get(&self, thread_id: &str) -> Result<ThreadInfo, DirectoryError> {
        Ok(self.inner.threads().await?.get(thread_id).await?.into())
    }

    /// Creates a new, empty thread in the scope.
    pub async fn create(&self) -> Result<Thread, DirectoryError> {
        let request =
            CreateRequest { scope: self.inner.options.scope.clone(), ..Default::default() };
        let created = self.inner.threads().await?.create(request).await?;
        Ok(Thread::new(Arc::clone(&self.inner), created.into(), Vec::new()))
    }

    /// Opens the existing thread `thread_id`, with the text messages of its
    /// history in the feed.
    ///
    /// The history is the agent's own lane, which holds its text turns and
    /// its calls.
    pub async fn open(&self, thread_id: &str) -> Result<Thread, DirectoryError> {
        let threads = self.inner.threads().await?;
        let (info, history) =
            tokio::try_join!(get_info(&threads, thread_id), self.history(&threads, thread_id))?;
        Ok(Thread::new(Arc::clone(&self.inner), info, history))
    }

    /// Deletes the thread `thread_id` with everything it holds. A
    /// [`Thread`] open on it is not ended: its later sends fail at the
    /// endpoint.
    pub async fn delete(&self, thread_id: &str) -> Result<(), DirectoryError> {
        Ok(self.inner.threads().await?.delete(thread_id).await?)
    }

    /// Every text message of the agent's lane in `thread_id`, oldest first.
    async fn history(
        &self,
        threads: &ThreadClient,
        thread_id: &str,
    ) -> Result<Vec<Update>, DirectoryError> {
        let user = ParticipantIdentity(self.inner.options.scope.clone());
        let agent = ParticipantIdentity(self.inner.options.agent_name.clone());
        let mut history = Vec::new();
        let mut page_token = String::new();
        loop {
            let request = GetItemsRequest {
                thread_id: thread_id.to_owned(),
                agent: self.inner.options.agent_name.clone(),
                page_token,
                limit: PAGE_SIZE,
                sort_order: agent_thread::SortOrder::Asc as i32,
            };
            let page = threads.items(request).await?;
            history
                .extend(page.items.iter().filter_map(|item| history_update(item, &user, &agent)));
            if page.next_page_token.is_empty() {
                return Ok(history);
            }
            page_token = page.next_page_token;
        }
    }
}

async fn get_info(threads: &ThreadClient, thread_id: &str) -> Result<ThreadInfo, DirectoryError> {
    Ok(threads.get(thread_id).await?.into())
}

/// `https://<project>/agents/<agent>/<deployment>/<endpoint>/v1` for the
/// project URL `server_url`.
fn endpoint_url(server_url: &str, options: &ThreadDirectoryOptions) -> String {
    let base = server_url.trim_end_matches('/');
    let base = if let Some(host) = base.strip_prefix("wss://") {
        format!("https://{host}")
    } else if let Some(host) = base.strip_prefix("ws://") {
        format!("http://{host}")
    } else {
        base.to_owned()
    };
    let deployment = options.named_deployment().unwrap_or(NO_DEPLOYMENT);
    format!("{base}/agents/{}/{deployment}/{}/v1", options.agent_name, options.endpoint)
}

/// A user or agent text message of the history. Tool calls, handoffs and
/// empty messages are not part of the feed.
fn history_update(
    item: &agent_thread::Item,
    user: &ParticipantIdentity,
    agent: &ParticipantIdentity,
) -> Option<Update> {
    let chat_item::Item::Message(message) = item.item.as_ref()?.item.as_ref()? else {
        return None;
    };
    let (origin, participant_identity) = match ChatRole::try_from(message.role).ok()? {
        ChatRole::User => (MessageOrigin::UserInput, user),
        ChatRole::Assistant => (MessageOrigin::AgentText, agent),
        ChatRole::Developer | ChatRole::System => return None,
    };
    let text: String = message
        .content
        .iter()
        .filter_map(|content| content.payload.as_ref().map(|Payload::Text(text)| text.as_str()))
        .collect();
    if text.is_empty() {
        return None;
    }
    let id = if message.id.is_empty() {
        format!("{}-{}", item.message_id, item.seq)
    } else {
        message.id.clone()
    };
    let timestamp = message.created_at.as_ref().and_then(|t| timestamp(t.seconds, t.nanos));
    Some(Update {
        id,
        timestamp: timestamp.unwrap_or(UNIX_EPOCH),
        origin,
        participant_identity: participant_identity.clone(),
        text,
        is_final: true,
    })
}

/// A protobuf timestamp, or `None` before the Unix epoch or out of range.
fn timestamp(seconds: i64, nanos: i32) -> Option<SystemTime> {
    let seconds = u64::try_from(seconds).ok()?;
    let nanos = u64::try_from(nanos).unwrap_or(0);
    UNIX_EPOCH.checked_add(Duration::from_secs(seconds))?.checked_add(Duration::from_nanos(nanos))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(deployment: Option<&str>) -> ThreadDirectoryOptions {
        ThreadDirectoryOptions {
            agent_name: "dentist".into(),
            endpoint: "frontend".into(),
            scope: "demo-user".into(),
            deployment: deployment.map(str::to_owned),
        }
    }

    #[test]
    fn thread_page_reads_the_title_and_ends_without_a_token() {
        let thread = agent_thread::Thread {
            thread_id: "AT_1".into(),
            attributes: HashMap::from([("title".to_owned(), "Renewal".to_owned())]),
            ..Default::default()
        };
        let page = ThreadPage::from(agent_thread::ListResponse {
            threads: vec![thread],
            next_page_token: "more".into(),
        });
        assert_eq!(page.threads[0].id, "AT_1");
        assert_eq!(page.threads[0].title.as_deref(), Some("Renewal"));
        assert_eq!(page.next, Some(PageToken("more".into())));

        let last = ThreadPage::from(agent_thread::ListResponse::default());
        assert!(last.threads.is_empty());
        assert_eq!(last.next, None);
    }

    #[test]
    fn endpoint_url_maps_the_project_url() {
        assert_eq!(
            endpoint_url("wss://p.livekit.cloud/", &options(None)),
            "https://p.livekit.cloud/agents/dentist/_/frontend/v1"
        );
        assert_eq!(
            endpoint_url("wss://p.livekit.cloud/", &options(Some(""))),
            "https://p.livekit.cloud/agents/dentist/_/frontend/v1"
        );
        assert_eq!(
            endpoint_url("wss://p.livekit.cloud/", &options(Some("production"))),
            "https://p.livekit.cloud/agents/dentist/_/frontend/v1"
        );
        assert_eq!(
            endpoint_url("ws://localhost:7880", &options(Some("staging"))),
            "http://localhost:7880/agents/dentist/staging/frontend/v1"
        );
    }
}
