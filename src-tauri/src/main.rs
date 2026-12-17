// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

// This is to initialize the GUI application level of BlendFarm
// In some sense - I need to make sure the BlendFarm service is up and running here.
#[tokio::main]
async fn main() {
    blenderfarm_lib::run().await;
}
