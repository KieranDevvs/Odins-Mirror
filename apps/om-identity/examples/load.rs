//! Load test: hold N signed-in connections open against a server, to measure
//! its memory per connected user.
//!
//!   cargo run --release -p om-identity --example load -- ws://127.0.0.1:47900/v1 <token> <count>

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use om_proto::identity::{IdEvent, IdRequest};
use tokio_tungstenite::tungstenite::Message;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let (url, token, n): (String, String, usize) = (a[1].clone(), a[2].clone(), a[3].parse()?);
    let host = url.trim_start_matches("ws://").split('/').next().unwrap().to_string();
    let mut held = Vec::new();
    for i in 0..n {
        let tcp = tokio::net::TcpStream::connect(&host).await?;
        let (mut ws, _) = tokio_tungstenite::client_async(url.as_str(), tcp).await?;
        ws.send(Message::Binary(om_proto::encode_hello_version(&om_proto::identity::our_id_version()).into())).await?;
        let _reply = ws.next().await;
        ws.send(Message::Binary(om_proto::encode(&IdRequest::Resume { token: token.clone() })?.into())).await?;
        match ws.next().await {
            Some(Ok(Message::Binary(b))) => match om_proto::decode::<IdEvent>(&b)? {
                IdEvent::SignedIn { .. } => {}
                other => anyhow::bail!("connection {i}: {other:?}"),
            },
            other => anyhow::bail!("connection {i}: {other:?}"),
        }
        // Keep reading (answers pings) in the background.
        held.push(tokio::spawn(async move { while let Some(Ok(_)) = ws.next().await {} }));
        if (i + 1) % 250 == 0 {
            println!("{} connected", i + 1);
        }
    }
    println!("holding {n} connections");
    tokio::time::sleep(Duration::from_secs(3600)).await;
    Ok(())
}
