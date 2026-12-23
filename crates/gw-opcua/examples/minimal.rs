//! A minimal OPC UA server with one node that changes every second, to try the
//! library with any client. It is not the gateway: it takes anonymous clients
//! without encryption, and therefore listens on this computer only.
//!
//! ```text
//! cargo run -p gw-opcua --example minimal -- [port]
//! ```
//!
//! The node is `ns=<index of urn:tiegate:minimal:points>;s=ticks`.
#![forbid(unsafe_code)]

use std::error::Error;
use std::time::Duration;

use opcua::nodes::Variable;
use opcua::server::diagnostics::NamespaceMetadata;
use opcua::server::node_manager::memory::{SimpleNodeManager, simple_node_manager};
use opcua::server::{ANONYMOUS_USER_TOKEN_ID, ServerBuilder, ServerEndpoint};
use opcua::types::{DataValue, NodeId};

/// Of the nodes. It must differ from the application URI.
const NAMESPACE: &str = "urn:tiegate:minimal:points";
const APPLICATION: &str = "urn:tiegate:minimal";

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let port: u16 = match std::env::args().nth(1) {
        Some(port) => port.parse()?,
        None => 4840,
    };
    let users = [ANONYMOUS_USER_TOKEN_ID.to_owned()];
    let namespace = NamespaceMetadata {
        namespace_uri: NAMESPACE.to_owned(),
        ..Default::default()
    };
    let (server, handle) = ServerBuilder::new()
        .application_name("TieGate minimal server")
        .application_uri(APPLICATION)
        .product_uri(APPLICATION)
        .host("127.0.0.1")
        .port(port)
        .discovery_urls(vec![format!("opc.tcp://127.0.0.1:{port}/")])
        .pki_dir(std::env::temp_dir().join("tiegate-minimal-pki"))
        .add_endpoint("open", ServerEndpoint::new_none("/", &users))
        .with_node_manager(simple_node_manager(namespace, "minimal"))
        .build()?;

    let manager = handle
        .node_managers()
        .get_of_type::<SimpleNodeManager>()
        .ok_or("the node manager is missing")?;
    let index = handle
        .get_namespace_index(NAMESPACE)
        .ok_or("the namespace is missing")?;
    let node = NodeId::new(index, "ticks");
    manager.address_space().write().add_variables(
        vec![Variable::new(&node, "ticks", "ticks", 0_u32)],
        &NodeId::objects_folder_id(),
    );

    let changing = handle.clone();
    tokio::spawn(async move {
        let mut every = tokio::time::interval(Duration::from_secs(1));
        for tick in (0..=u32::MAX).cycle() {
            every.tick().await;
            let value = DataValue::new_now(tick);
            if let Err(status) = manager.set_value(changing.subscriptions(), &node, None, value) {
                eprintln!("could not set the value: {status}");
            }
        }
    });
    let stopping = handle.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            stopping.cancel();
        }
    });

    println!("opc.tcp://127.0.0.1:{port}/ (namespace index {index}); Ctrl-C ends it");
    server.run().await.map_err(Into::into)
}
