use std::{
    collections::HashSet,
    fs,
    path::Path,
    sync::mpsc,
    thread,
    time::Duration,
};

use nostr_sdk::prelude::*;
use serde_json::Value;

pub struct LocalSignerRuntime {
    pub clawstr_uri: String,
    pub nscript_uri: String,
}

pub fn start(
    key_file: &Path,
    relay_urls: &[String],
) -> Result<LocalSignerRuntime, String> {
    if relay_urls.is_empty() {
        return Err("local NIP-46 signer requires at least one relay".into());
    }
    let secret = fs::read_to_string(key_file)
        .map_err(|e| format!("read local signer key {}: {e}", key_file.display()))?;
    let keys = Keys::parse(secret.trim()).map_err(|e| format!("parse local signer key: {e}"))?;
    let relays = relay_urls
        .iter()
        .map(|url| RelayUrl::parse(url).map_err(|e| format!("invalid signer relay {url}: {e}")))
        .collect::<Result<Vec<_>, _>>()?;
    let clawstr_secret = Keys::generate().secret_key().to_secret_hex();
    let nscript_secret = Keys::generate().secret_key().to_secret_hex();
    let bunker_uri = |secret: String| {
        nostr::nips::nip46::NostrConnectUri::Bunker {
            remote_signer_public_key: keys.public_key(),
            relays: relays.clone(),
            secret: Some(secret),
        }
        .to_string()
    };
    let clawstr_uri = bunker_uri(clawstr_secret.clone());
    let nscript_uri = bunker_uri(nscript_secret.clone());

    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("clawstr-nip46-signer".into())
        .spawn(move || signer_thread(keys, relays, clawstr_secret, nscript_secret, ready_tx))
        .map_err(|e| format!("start local NIP-46 signer: {e}"))?;
    ready_rx
        .recv_timeout(Duration::from_secs(30))
        .map_err(|_| "local NIP-46 signer did not become ready within 30 seconds".to_owned())??;

    Ok(LocalSignerRuntime {
        clawstr_uri,
        nscript_uri,
    })
}

fn signer_thread(
    keys: Keys,
    relays: Vec<RelayUrl>,
    clawstr_secret: String,
    nscript_secret: String,
    ready_tx: mpsc::SyncSender<Result<(), String>>,
) {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = ready_tx.send(Err(error.to_string()));
            eprintln!("local NIP-46 signer runtime failed: {error}");
            return;
        }
    };
    let setup = runtime.block_on(async {
        let client = Client::new();
        for relay in &relays {
            client.add_relay(relay.clone()).await?;
        }
        client.connect().and_wait(Duration::from_secs(10)).await;
        let notifications = client.notifications();
        client
            .subscribe(
                Filter::new()
                    .kind(Kind::NostrConnect)
                    .pubkey(keys.public_key())
                    // This is a live inbox. A zero limit can be interpreted as
                    // an empty result set by relays and SDKs, which silently
                    // prevents the signer from receiving NIP-46 requests.
                    .since(Timestamp::now()),
            )
            .await?;
        Ok::<(Client, _), nostr_sdk::prelude::Error>((client, notifications))
    });
    let (client, mut notifications) = match setup {
        Ok(setup) => setup,
        Err(error) => {
            let _ = ready_tx.send(Err(error.to_string()));
            eprintln!("local NIP-46 signer setup failed: {error}");
            return;
        }
    };
    let _ = ready_tx.send(Ok(()));
    eprintln!("local NIP-46 signer ready for {}", keys.public_key());
    let result = runtime.block_on(async {
        let mut authorized_clients = HashSet::<PublicKey>::new();
        let mut seen = HashSet::<String>::new();
        while let Some(notification) = notifications.next().await {
            let ClientNotification::Event { event, .. } = notification else {
                continue;
            };
            if !seen.insert(event.id.to_hex()) {
                continue;
            }
            if seen.len() > 4096 {
                seen.clear();
            }
            if let Err(error) = handle_event(
                &client,
                &keys,
                &event,
                &clawstr_secret,
                &nscript_secret,
                &mut authorized_clients,
            )
            .await
            {
                eprintln!("local NIP-46 request failed: {error}");
            }
        }
        Ok::<(), nostr_sdk::prelude::Error>(())
    });
    if let Err(error) = result {
        eprintln!("local NIP-46 signer stopped: {error}");
    }
}

async fn handle_event(
    client: &Client,
    keys: &Keys,
    event: &Event,
    clawstr_secret: &str,
    nscript_secret: &str,
    authorized_clients: &mut HashSet<PublicKey>,
) -> Result<(), String> {
    let plaintext = keys
        .nip44_decrypt(&event.pubkey, &event.content)
        .map_err(|e| format!("decrypt request: {e}"))?;
    let message = NostrConnectMessage::from_json(&plaintext)
        .map_err(|e| format!("parse NIP-46 request: {e}"))?;
    let NostrConnectMessage::Request { id, method, params } = message else {
        return Ok(());
    };
    eprintln!("local NIP-46 request {} from {}", method, event.pubkey);

    if method == NostrConnectMethod::Connect {
        let requested_remote = params
            .first()
            .and_then(|value| PublicKey::from_hex(value).ok());
        let supplied_secret = params.get(1).map(String::as_str).unwrap_or_default();
        let accepted = requested_remote == Some(keys.public_key())
            && (supplied_secret == clawstr_secret || supplied_secret == nscript_secret);
        if !accepted {
            eprintln!("local NIP-46 connection rejected from {}", event.pubkey);
            return Ok(());
        }
        eprintln!("local NIP-46 connection accepted from {}", event.pubkey);
        authorized_clients.insert(event.pubkey);
        return publish_response(
            client,
            keys,
            event.pubkey,
            id,
            NostrConnectResponse::with_result(ResponseResult::Ack),
        )
        .await;
    }

    if !authorized_clients.contains(&event.pubkey) {
        return Ok(());
    }

    // NScript sends the standard unsigned event template without `pubkey`;
    // the signer supplies its identity. If a client does include a pubkey, it
    // must match this signer so the daemon cannot be used to sign as someone
    // else (or return an event whose author differs from the configured key).
    let params = if method == NostrConnectMethod::SignEvent {
        let mut params = params;
        let encoded = params
            .first_mut()
            .ok_or_else(|| "sign_event request has no event template".to_owned())?;
        let mut template: Value = serde_json::from_str(encoded)
            .map_err(|e| format!("parse sign_event template: {e}"))?;
        let object = template
            .as_object_mut()
            .ok_or_else(|| "sign_event template must be a JSON object".to_owned())?;
        match object.get("pubkey").and_then(Value::as_str) {
            Some(pubkey) if PublicKey::from_hex(pubkey).ok() == Some(keys.public_key()) => {}
            Some(_) => return Err("sign_event pubkey does not match local signer".into()),
            None => {
                object.insert("pubkey".into(), Value::String(keys.public_key().to_hex()));
            }
        }
        *encoded = serde_json::to_string(&template)
            .map_err(|e| format!("encode sign_event template: {e}"))?;
        params
    } else {
        params
    };
    let request = NostrConnectRequest::from_message(method, params)
        .map_err(|e| format!("invalid NIP-46 request: {e}"))?;
    let response = match request {
        NostrConnectRequest::GetPublicKey => {
            NostrConnectResponse::with_result(ResponseResult::GetPublicKey(keys.public_key()))
        }
        NostrConnectRequest::SignEvent(unsigned) => {
            let signed = unsigned
                .finalize(keys)
                .map_err(|e| format!("sign requested event: {e}"))?;
            NostrConnectResponse::with_result(ResponseResult::SignEvent(Box::new(signed)))
        }
        NostrConnectRequest::Nip44Encrypt { public_key, text } => {
            let ciphertext = keys
                .nip44_encrypt(&public_key, &text)
                .map_err(|e| format!("NIP-44 encrypt: {e}"))?;
            NostrConnectResponse::with_result(ResponseResult::Nip44Encrypt { ciphertext })
        }
        NostrConnectRequest::Nip44Decrypt { public_key, ciphertext } => {
            let plaintext = keys
                .nip44_decrypt(&public_key, &ciphertext)
                .map_err(|e| format!("NIP-44 decrypt: {e}"))?;
            NostrConnectResponse::with_result(ResponseResult::Nip44Decrypt { plaintext })
        }
        NostrConnectRequest::Nip04Encrypt { public_key, text } => {
            let ciphertext = keys
                .nip04_encrypt(&public_key, &text)
                .map_err(|e| format!("NIP-04 encrypt: {e}"))?;
            NostrConnectResponse::with_result(ResponseResult::Nip04Encrypt { ciphertext })
        }
        NostrConnectRequest::Nip04Decrypt { public_key, ciphertext } => {
            let plaintext = keys
                .nip04_decrypt(&public_key, &ciphertext)
                .map_err(|e| format!("NIP-04 decrypt: {e}"))?;
            NostrConnectResponse::with_result(ResponseResult::Nip04Decrypt { plaintext })
        }
        NostrConnectRequest::Ping => NostrConnectResponse::with_result(ResponseResult::Pong),
        NostrConnectRequest::Connect { .. } => unreachable!("connect handled above"),
    };
    publish_response(client, keys, event.pubkey, id, response).await
}

async fn publish_response(
    client: &Client,
    keys: &Keys,
    receiver: PublicKey,
    id: String,
    response: NostrConnectResponse,
) -> Result<(), String> {
    let message = NostrConnectMessage::response(id, response);
    let event = NostrConnectEventBuilder::new(receiver, message)
        .finalize(keys)
        .map_err(|e| format!("build NIP-46 response: {e}"))?;
    client
        .send_event(&event)
        .await
        .map(|_| ())
        .map_err(|e| format!("publish NIP-46 response: {e}"))
}
