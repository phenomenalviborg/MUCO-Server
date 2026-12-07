use byteorder::{ByteOrder, LittleEndian};
use tokio::{net::TcpStream, io::{AsyncReadExt, AsyncWriteExt}};

use crate::{dequeue::dequeue_msg, discover_server::find_local_server_ip, network_version::NETWORK_VERSION_NUMBER};

/// Relay address override, e.g. `MUCO_RELAY_ADDR=127.0.0.1:1302`.
/// When set, mDNS discovery is skipped entirely. mDNS stays the default
/// when the variable is unset or empty.
const RELAY_ADDR_ENV: &str = "MUCO_RELAY_ADDR";

fn relay_addr_from_env() -> Option<String> {
    std::env::var(RELAY_ADDR_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn spawn_relay_server_connection_process(server_to_main: tokio::sync::mpsc::Sender<Vec<u8>>, reconnect: bool, device_id: u32) -> tokio::sync::mpsc::Sender<Vec<u8>> {
    let (main_to_server, mut server_from_main) = tokio::sync::mpsc::channel::<Vec<u8>>(100);
    tokio::spawn(async move {
        loop {
            let addr = match relay_addr_from_env() {
                Some(addr) => {
                    println!("using relay address from {RELAY_ADDR_ENV}: {addr}");
                    addr
                }
                None => {
                    // find_local_server_ip blocks until a service is found. Run it on the
                    // blocking pool: calling it directly on an async worker starves the
                    // runtime (on a 1-CPU host nothing else, including the HTTP server, runs).
                    match tokio::task::spawn_blocking(find_local_server_ip).await {
                        Ok(Some(addr)) => addr,
                        _ => {
                            println!("failed to find server, retrying in 5 seconds...");
                            tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                            continue;
                        }
                    }
                }
            };
            println!("found server at address: {addr}");

            let mut static_buffer = [0; 1024];
            let mut input_buffer = Vec::new();

            let mut stream = match TcpStream::connect(&addr).await {
                Ok(stream) => stream,
                Err(e) => {
                    println!("failed to connect to relay server at {addr}: {e}, retrying in 5 seconds...");
                    tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                    continue;
                }
            };

            // Send initial handshake data
            stream.write(NETWORK_VERSION_NUMBER).await.unwrap();
            let mut my_device_id = [0, 0, 0, 0];
            LittleEndian::write_u32(&mut my_device_id, device_id);
            stream.write(&my_device_id).await.unwrap();

            // Ensure data is flushed to server before entering select loop
            stream.flush().await.unwrap();

            'connected: loop {
                tokio::select! {
                    biased;
                    result = server_from_main.recv() => {
                        let msg = match result {
                            Some(msg) => msg,
                            None => {
                                println!("server disconnected");
                            break;
                            }
                        };

                        match stream.write_all(&msg).await {
                            Ok(_) => {},
                            Err(err) => {
                                println!("error while writing to stream: {err}, restarting connection process");
                                tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
                                break 'connected;
                            },
                        }
                    }
                    result = stream.read(&mut static_buffer) => {
                        let len = match result {
                            Ok(len) => len,
                            Err(e) => {
                                println!("error while reading from socket: {e}, restarting connection");
                                tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
                                break 'connected;
                            }
                        };
                        if len == 0 {
                            println!("server died");
                            break;
                        }
                        input_buffer.extend(&static_buffer[..len]);
                        
                        while let Some((begin, end)) = dequeue_msg(&mut input_buffer) {
                            let bytes = input_buffer[begin..end].to_vec();
                            match server_to_main.send(bytes).await {
                                Ok(_) => {}
                                Err(_) => {
                                    println!("main has gone away, closing");
                                    return;
                                }
                            }
                            input_buffer.drain(..end);
                        }
                    }
                }
            }
            if !reconnect {
                return
            }
        }
    });
    main_to_server
}
