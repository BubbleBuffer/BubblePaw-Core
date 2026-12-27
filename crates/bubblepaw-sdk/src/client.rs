//! One client for a BubblePaw host, embedded in this process or attached to
//! the host that owns a data directory. Every call goes to the host-API method
//! table through the same session loop as `bubblepaw stdio`.
//!
//! Without the `host` feature only the remote forms exist: [`Client::attach`]
//! and [`Client::connect_remote`].
#[cfg(feature = "host")]
use crate::host::{Host, HostBuilder};
#[cfg(feature = "host")]
use bubblepaw_core::{CancellationToken, Store};
#[cfg(feature = "host")]
use bubblepaw_runner::{
    host_attach,
    host_config::{self, HostConfig},
    host_lifetime::HostLifetime,
    host_transport::{self, HostEndpoint},
    remote::{RemoteServeOptions, RemoteServer, SessionBackend},
    session_host::host_context::HostContext,
};
use bubblepaw_runner::{
    host_client::HostClient,
    remote::{RemoteConnect, RemoteError},
};
use serde_json::Value;
#[cfg(not(target_arch = "wasm32"))]
use std::{path::Path, time::Duration};

pub use bubblepaw_runner::host_client::{ClientError, Notifications};

#[cfg(not(target_arch = "wasm32"))]
/// How long `attach` waits for a host that is still starting.
const ATTACH_WAIT: Duration = Duration::from_secs(5);

/// A host-API client. Embedded, it owns the host: it publishes the control
/// endpoint and `host.json` so other clients and `bubblepaw run` attach to it,
/// and `close` stops it. Attached, `close` only ends the session.
///
/// Every constructor and method must run inside a Tokio runtime.
pub struct Client {
    session: HostClient,
    /// `Some` exactly when this client embedded the host.
    #[cfg(feature = "host")]
    embedded: Option<Embedded>,
}

#[cfg(feature = "host")]
struct Embedded {
    owner: Owner,
    lifetime: HostLifetime,
    stop: CancellationToken,
    endpoint: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
}

#[cfg(feature = "host")]
/// What an embedded client serves: a host an embedder built, or the CLI
/// host's own context.
enum Owner {
    Builder(Box<Host>),
    Configured(Box<HostContext>),
}

impl Client {
    #[cfg(feature = "host")]
    /// Build the host and serve it from this process. A store with a data
    /// directory publishes its endpoint there, as a CLI host does; an
    /// in-memory store serves this client only.
    pub async fn embedded(builder: HostBuilder) -> Result<Self, ClientError> {
        let host = builder.build().map_err(host_error)?;
        let lifetime = HostLifetime::default();
        lifetime.register(host.harness.clone());
        let stop = CancellationToken::new();
        let endpoint = match host.store.data_dir() {
            Some(data_dir) => {
                let endpoint = HostEndpoint::bind(data_dir).await.map_err(host_error)?;
                Some(tokio::spawn(host_attach::serve_embedded(
                    endpoint,
                    host.store.clone(),
                    lifetime.clone(),
                    host.api().clone(),
                    stop.clone(),
                )))
            }
            None => None,
        };
        Ok(Self {
            session: HostClient::in_process(host.api().clone()),
            embedded: Some(Embedded {
                owner: Owner::Builder(Box::new(host)),
                lifetime,
                stop,
                endpoint,
            }),
        })
    }

    #[cfg(feature = "host")]
    /// Serve the CLI host's own context for `config` from this process: the
    /// host `bubblepaw stdio` runs with the same configuration, with its
    /// providers, live provider reload and model roles. It publishes the
    /// control endpoint and `host.json` like a CLI host.
    pub async fn embedded_configured(config: HostConfig) -> Result<Self, ClientError> {
        let store = config.open_store().map_err(host_error)?;
        Self::serve_configured(config, store).await
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Attach to the host, CLI or embedded, that owns `data_dir`.
    pub async fn attach(data_dir: impl AsRef<Path>) -> Result<Self, ClientError> {
        Ok(Self {
            session: HostClient::attach(data_dir.as_ref(), ATTACH_WAIT).await?,
            #[cfg(feature = "host")]
            embedded: None,
        })
    }

    /// Connect to a paired host through a relay (see [`crate::remote`]). The
    /// client has the same calls and notifications as a local one, limited by
    /// the profile the host gave this device; it counts as attached, and
    /// `close` ends only this session.
    pub async fn connect_remote(options: RemoteConnect) -> Result<Self, RemoteError> {
        Ok(Self {
            session: bubblepaw_runner::remote::connect(options).await?,
            #[cfg(feature = "host")]
            embedded: None,
        })
    }

    #[cfg(feature = "host")]
    /// Serve this embedded host to paired devices (through a relay or its own
    /// endpoint, as `options.reach` says) until the returned server is shut down
    /// or dropped. Attached clients cannot serve.
    pub fn serve_remote(&self, options: RemoteServeOptions) -> Result<RemoteServer, ClientError> {
        let embedded = self.embedded.as_ref().ok_or_else(|| {
            ClientError::Host("only a client that embeds its host can serve it remotely".into())
        })?;
        let ctx = match &embedded.owner {
            Owner::Builder(host) => host.api().clone(),
            Owner::Configured(context) => context.ctx().clone(),
        };
        RemoteServer::start(options, Some(SessionBackend::Context(Box::new(ctx))))
            .map_err(host_error)
    }

    #[cfg(feature = "host")]
    /// Attach when another process owns `data_dir`; otherwise open its store,
    /// pass it to `build` and embed the host. `build` runs only when this
    /// process becomes the owner.
    pub async fn open(
        data_dir: impl AsRef<Path>,
        build: impl FnOnce(Store) -> anyhow::Result<HostBuilder>,
    ) -> Result<Self, ClientError> {
        let data_dir = data_dir.as_ref();
        match Self::own_or_attach(data_dir, || Store::open_data_dir(data_dir)).await? {
            Ok(store) => Self::embedded(build(store).map_err(host_error)?).await,
            Err(attached) => Ok(attached),
        }
    }

    #[cfg(feature = "host")]
    /// Attach when another process owns the configured data directory;
    /// otherwise embed the CLI host's context as
    /// [`Client::embedded_configured`] does.
    pub async fn open_configured(config: HostConfig) -> Result<Self, ClientError> {
        match Self::own_or_attach(config.data_dir(), || config.open_store()).await? {
            Ok(store) => Self::serve_configured(config, store).await,
            Err(attached) => Ok(attached),
        }
    }

    #[cfg(feature = "host")]
    /// The opened store when this process becomes the owner of `data_dir`,
    /// or a client attached to its owner.
    async fn own_or_attach(
        data_dir: &Path,
        open: impl Fn() -> anyhow::Result<Store>,
    ) -> Result<Result<Store, Self>, ClientError> {
        let deadline = tokio::time::Instant::now() + ATTACH_WAIT;
        loop {
            // Opening shares a store this process already owns, so a host
            // this process serves is found by its published pid instead.
            let own = host_transport::read_host_metadata(data_dir)
                .ok()
                .flatten()
                .is_some_and(|host| host.pid == std::process::id());
            if own {
                return Self::attach(data_dir).await.map(Err);
            }
            match open() {
                Ok(store) => return Ok(Ok(store)),
                Err(error) if host_attach::is_owned(&error) => {
                    // The owner may still be publishing, or may be stopping.
                    match HostClient::attach(data_dir, Duration::from_millis(100)).await {
                        Ok(session) => {
                            return Ok(Err(Self {
                                session,
                                embedded: None,
                            }));
                        }
                        Err(error) if tokio::time::Instant::now() >= deadline => {
                            return Err(error);
                        }
                        Err(_) => continue,
                    }
                }
                Err(error) => return Err(host_error(error)),
            }
        }
    }

    #[cfg(feature = "host")]
    /// The CLI host's startup on an opened store: housekeeping, the endpoint,
    /// then the host context.
    async fn serve_configured(config: HostConfig, store: Store) -> Result<Self, ClientError> {
        let data_dir = config.data_dir().to_owned();
        host_config::prepare_store(&store, &data_dir, config.settings()).map_err(host_error)?;
        let endpoint = HostEndpoint::bind(&data_dir).await.map_err(host_error)?;
        let lifetime = HostLifetime::default();
        let request = config.into_request();
        let context = match HostContext::start(request, store.clone(), lifetime.clone(), None).await
        {
            Ok(context) => context,
            Err(error) => {
                drop(endpoint);
                let _ = lifetime.shutdown().await;
                return Err(host_error(error));
            }
        };
        let stop = CancellationToken::new();
        let ctx = context.ctx().clone();
        let endpoint = tokio::spawn(host_attach::serve_embedded(
            endpoint,
            store,
            lifetime.clone(),
            ctx.clone(),
            stop.clone(),
        ));
        Ok(Self {
            session: HostClient::in_process(ctx),
            embedded: Some(Embedded {
                owner: Owner::Configured(Box::new(context)),
                lifetime,
                stop,
                endpoint: Some(endpoint),
            }),
        })
    }

    /// Call one host-API method and return its `result`. A request whose
    /// session ends before the reply fails with [`ClientError::Disconnected`]
    /// and is never sent again.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value, ClientError> {
        self.session.call(method, params).await
    }

    /// Notifications from now on, in the stdio shapes: `event`, and
    /// `events.gap` (recover with `events.after`).
    pub fn subscribe(&self) -> Notifications {
        self.session.subscribe()
    }

    /// Whether this client is attached to a host that was already running,
    /// reached through its published `host.json`, rather than embedding one.
    /// It is decided when the client is created and never changes: `attach`
    /// always returns an attached client, `embedded` and `embedded_configured`
    /// never do, and `open` and `open_configured` return one that embedded the
    /// host (`false`) or found its owner (`true`). An attached client's
    /// `close` ends its own session only, and a host that has no provider yet
    /// is configured through `config.set` and `roles.set_main` calls on either kind of client.
    pub fn is_attached(&self) -> bool {
        #[cfg(feature = "host")]
        {
            self.embedded.is_none()
        }
        #[cfg(not(feature = "host"))]
        {
            true
        }
    }

    #[cfg(feature = "host")]
    /// The host an embedder built, or `None` when attached or configured.
    pub fn host(&self) -> Option<&Host> {
        match &self.embedded.as_ref()?.owner {
            Owner::Builder(host) => Some(host),
            Owner::Configured(_) => None,
        }
    }

    /// Embedded: end attached sessions, remove `host.json` and stop the host.
    /// Attached: end this session only.
    pub async fn close(self) -> Result<(), ClientError> {
        self.session.close().await;
        #[cfg(feature = "host")]
        if let Some(embedded) = self.embedded {
            return embedded.shutdown().await;
        }
        Ok(())
    }
}

#[cfg(feature = "host")]
impl Embedded {
    async fn shutdown(self) -> Result<(), ClientError> {
        let embedded = self;
        embedded.stop.cancel();
        let served = match embedded.endpoint {
            Some(endpoint) => endpoint
                .await
                .map_err(|error| ClientError::Host(error.to_string()))?
                .map_err(host_error),
            None => Ok(()),
        };
        let stopped = embedded.lifetime.shutdown().await.map_err(host_error);
        let ended = match embedded.owner {
            Owner::Builder(host) => {
                drop(host);
                Ok(())
            }
            Owner::Configured(context) => context.shutdown().await.map_err(host_error),
        };
        served?;
        stopped?;
        ended
    }
}

#[cfg(feature = "host")]
fn host_error(error: anyhow::Error) -> ClientError {
    ClientError::Host(format!("{error:#}"))
}
