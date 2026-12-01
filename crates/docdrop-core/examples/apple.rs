//! Prints which of Apple's device software docdrop finds, and whether its service answers.
//!
//!   cargo run -p docdrop-core --example apple

#[tokio::main]
async fn main() {
    println!("installed: {:?}", docdrop_core::apple_software());
    println!("service answering: {}", docdrop_core::service_running().await);
}
