//! Show what a board reports, or send it one command first.
//! control ADDRESS [COMMAND [NAME=NUMBER]...]
use hc_driver_sdk::protocol::{DeviceConfig, Json, ProxyBinding};
use hc_driver_sdk::{Driver, ctx::Ctx};
use std::collections::HashMap;
use std::sync::Arc;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let host = args
        .next()
        .ok_or_else(|| anyhow::anyhow!("which address?"))?;
    let command = args.next();
    let mut params = Json::new();
    for a in args {
        if let Some((k, v)) = a.split_once('=') {
            params.insert(k.into(), v.parse::<f64>()?.into());
        }
    }
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let device = DeviceConfig {
        device_id: 1,
        name: "EAV ARC".into(),
        address: None,
        properties: HashMap::from([("Host".into(), host)]),
        proxies: vec![ProxyBinding {
            proxy_id: 10,
            kind: "avswitch".into(),
            binding_id: 5001,
            name: "EAV ARC".into(),
        }],
    };
    let driver = Arc::new(eav_arc::EavArc::new(Ctx::new(
        1,
        tx,
        device,
        HashMap::new(),
    )));
    driver.clone().start().await?;
    let result = match command {
        Some(c) => driver.command(5001, &c, &params).await,
        None => Ok(()),
    };
    while let Ok(line) = rx.try_recv() {
        println!("{line}");
    }
    result
}
