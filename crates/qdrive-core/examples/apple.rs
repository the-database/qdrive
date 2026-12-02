//! Prints which of Apple's device software qdrive finds, and whether its service answers.
//!
//!   cargo run -p qdrive-core --example apple

#[tokio::main]
async fn main() {
    println!("installed: {:?}", qdrive_core::apple_software());
    println!("service answering: {}", qdrive_core::service_running().await);
}
