/* DEV Blog

    Issue: files provider are stored in memory, and do not recover after application restart.
        - mitigate this by using a persistent storage solution instead of memory storage.

    Issue: Cannot debug this application unless it is built completely. See if there's a way to run debug mode without building the app entirely.
*/

use super::{blend_farm::BlendFarm, data_store::sqlite_job_store::SqliteJobStore};
use crate::network::client::Client as NetworkController;
use crate::services::blend_farm::BlendFarmError;
use crate::services::server::ServerEvent;
use crate::{
    domains::job_store::{JobError, JobStore},
    models::{
        app_service::AppService,
        blender_action::BlenderAction,
        job::{CreatedJobDto, JobAction},
        server_setting::ServerSetting,
        setting_action::SettingsAction,
        ticket::Ticket,
        // worker::Worker,
    },
    routes::{index::*, job::*, remote_render::*, settings::*, util::*}, // worker::*
};
use async_trait::async_trait;
use blender_rs::{
    //blend_file::BlendFile,
    blender::{Blender, ComputerGraphicsProgram},
    manager::Manager as BlenderManager,
    models::mode::RenderMode,
};
use futures::{SinkExt, StreamExt, channel::mpsc};
// use iroh_quinn::Connection;
use semver::Version;
use sqlx::{Pool, Sqlite};
use std::path::PathBuf;
use std::sync::Arc;
use tauri::{self, Url};
use tokio::{select, spawn, sync::Mutex};

#[derive(Debug)]
pub enum QueryMode {
    Local,
    Remote,
    // TODO: Let's figure this one out somehow
    Both,
}

#[derive(Debug, PartialEq)]
pub enum Origin {
    /// pathbuf is always guarantee to have a valid blender location.
    Local(PathBuf),
    Online(Url),
}

// TODO: Explain why I need this? How does Origin comes to play here? Why can't we use package instead?
#[derive(Debug)]
pub struct BlenderQuery {
    pub version: Version,
    pub origin: Origin,
}

impl BlenderQuery {
    pub fn is_install_locally(&self) -> bool {
        match self.origin {
            Origin::Local(_) => true,
            _ => false,
        }
    }

    pub fn link(&self) -> String {
        match &self.origin {
            Origin::Local(path) => path.to_str().unwrap_or_default().to_string(),
            Origin::Online(url) => url.to_string(),
        }
    }

    pub fn parent_dir(&self) -> String {
        match &self.origin {
            Origin::Local(path) => path
                .parent()
                .and_then(|f| Some(f.as_os_str().to_str().unwrap().to_owned()))
                .unwrap_or_else(|| "".to_owned()),
            Origin::Online(_) => "".to_owned(),
        }
    }
}

// TODO: Worker will only be created when it's discovered by network node (iroh)
// In this case, these are the command to send to the worker already connected from iroh.
// #[derive(Debug)]
// pub enum WorkerAction {
//     Get(Sender<Option<Worker>>),
//     List(Sender<Option<Vec<Worker>>>),
// }

#[derive(Debug)]
pub enum UiCommand {
    Job(JobAction),
    UploadFile(PathBuf),
    // TODO: For future works - but I think worker will broadcast message of their status updates. E.g. Blender Status. No rapid burst
    // Worker(WorkerAction),
    Settings(SettingsAction),
    Blender(BlenderAction),
}

pub struct TauriApp {
    job_store: SqliteJobStore,
    settings: ServerSetting,
    manager: BlenderManager,
}

impl TauriApp {
    // Clear worker database before usage!
    // pub async fn clear_workers_collection(mut self) -> Self {
    //     if let Err(e) = self.worker_store.clear_worker().await {
    //         eprintln!("Error clearing worker database! {e:?}");
    //     }
    //     self
    // }

    pub fn new(manager: BlenderManager, pool: &Pool<Sqlite>) -> Self {
        Self {
            job_store: SqliteJobStore::new(pool.clone()),
            settings: ServerSetting::load(),
            manager,
        }
    }

    // Create a builder to make Tauri application
    pub fn init_tauri_plugins<R: tauri::Runtime>(builder: tauri::Builder<R>) -> tauri::Builder<R> {
        builder
            .plugin(tauri_plugin_cli::init())
            .plugin(tauri_plugin_os::init())
            .plugin(tauri_plugin_fs::init())
            .plugin(tauri_plugin_persisted_scope::init())
            .plugin(tauri_plugin_shell::init())
            .plugin(tauri_plugin_dialog::init())
    }

    // The idea here is to generate new task based on job creation.
    // TODO: Explain the expect behaviour for this method before reference it.
    #[allow(dead_code)]
    fn generate_tasks(job: &CreatedJobDto, chunks: i32) -> Vec<Ticket> {
        // mode may be removed soon, we'll see?
        let (time_start, time_end) = match AsRef::<RenderMode>::as_ref(&job.item) {
            RenderMode::Animation { start, end } => (start, end),
            RenderMode::Frame(frame) => (frame, frame),
        };

        // What if it's in the negative? e.g. [-200, 2 ] ? would this result to -180 and what happen to the equation?
        // ^^^^ TODO: This is a good example for unit test!
        let step = time_end - time_start;
        let max_step = step / chunks;
        let mut tasks = Vec::with_capacity(max_step as usize);

        for i in 0..=max_step {
            // current start block location.
            let block = time_start + i * chunks;

            let mut start = block;
            if i > 0 {
                // inclusive start
                start += 1;
            }

            let end = block + chunks;
            let end = match end.cmp(&time_end) {
                std::cmp::Ordering::Less => end,
                _ => time_end.to_owned(),
            };

            // TODO: Find a way to handle this error.
            // It should only error if we don't have permission to temp cache storage location
            let task =
                Ticket::from(job.clone(), start, end).expect("Should be able to create task!");
            tasks.push(task);
        }

        tasks
    }

    async fn handle_job_command(&mut self, job_action: JobAction, _client: &mut NetworkController) {
        match job_action {
            JobAction::RenderList(id, mut sender) => {
                // send a list of completed render image collection.
                let result = self.job_store.get_job(&id).await;
                if let Err(e) = result {
                    eprintln!("Unable to query result from database! {e:?}");
                    sender.cancellation();
                    return;
                }

                let _list = match result.unwrap() {
                    Some(job) => {
                        vec![job.item]
                    }
                    None => Vec::new(),
                };

                // sender.send(list);
            }
            JobAction::Find(job_id, sender) => {
                match self.job_store.get_job(&job_id).await {
                    Ok(job) => sender.send(job),
                    Err(_) => sender.send(None),
                };
            }
            // TODO: Consider returning a Result<(), JobError>
            JobAction::Update(job) => {
                // as long as the uuid exist in the database, we should be fine to update the job entry.
                if let Err(e) = self.job_store.update_job(job).await {
                    eprintln!("Fail to update job! {e:?}");
                }
            }
            JobAction::Create(job, mut sender) => {
                let result = self.job_store.add_job(job).await;
                let result = result.map_err(|e| JobError::DatabaseError(e.to_string()));
                match result {
                    Ok(create) => {
                        if let Err(e) = sender.send(create) {
                            eprintln!("Local receiver was dropped!");
                        }
                    }
                    Err(e) => {
                        eprintln!("Unable to add job! {e:?}");
                        sender.cancellation();
                    }
                };
            }
            JobAction::Kill(job_id) => {
                if let Err(e) = self.job_store.delete_job(&job_id).await {
                    eprintln!("Receiver/sender should not be dropped! {e:?}");
                }
                // TODO: Broadcast this message for global refresh
                let _server_event = ServerEvent::RemoveJob(job_id);
                // client.send_broadcast_message(server_event).await;
            }
            // TODO: Figure out how we can handle/process this command. How does this get sent out? Do we ask when the user loads the job information or request an update?
            // JobAction::AskForCompletedList(job_id) => {
            //     let server_event = ServerEvent::RequestJobInfo(job_id);
            //     if let Err(e) = client.send_broadcast_message(server_event).await {
            //         eprintln!("Unable to broadcast message! {e:?}");
            //     }
            // }
            JobAction::All(mut sender) => {
                /*
                    There's something wrong with this datastructure.
                    On first call, this command works as expected,
                    however additional call afterward does not let this function continue or invoke?
                    I must be waiting for something here?
                */
                // TODO: Consider looking into using Iter() mutations. Like Stream
                let result = self.job_store.list_all().await;

                let list = result.unwrap_or_default();

                if let Err(e) = sender.send(list) {
                    eprintln!("Fail to send data back! {e:?}");
                }
            } /*
              JobAction::Advertise(job_id) =>
              // Here we will simply add the job to the database, and let client poll them!
              {
                  let result = match self.job_store.get_job(&job_id).await {
                      Ok(job) => job,
                      Err(e) => {
                          eprintln!("No Job record found! Skipping! {e:?}");
                          return ();
                      }
                  };

                  // first make the file available on the network
                  if let Some(job) = result {
                      let project_file: &BlendFile = job.item.as_ref();
                      let file_name = project_file
                          .to_path()
                          .file_name()
                          .expect("Must have a valid blender file name!"); // this is &OsStr
                      let _path: &PathBuf = job.item.as_ref();

                      println!("Reached to this point of code {file_name:?}");

                      // Once job is initiated, we need to be able to provide the files for network distribution.
                      // let _provider = ProviderRule::Default(path.to_path_buf());
                      // if let Err(e) = client.start_providing(&provider).await {
                      //     eprintln!("Fail to provide file! {e:?}");
                      //     return;
                      // }

                      // let tasks = Self::generate_tasks(
                      //     &job,
                      //     MAX_FRAME_CHUNK_SIZE
                      //     );

                      // // so here's the culprit. We're waiting for a peer to become idle and inactive waiting for the next job
                      // for task in tasks {
                      //     // problem here - I'm getting one client to do all of the rendering jobs, not the inactive one.
                      //     // Perform a round-robin selection instead.

                      //     println!("Sending task to {:?} \nRange( {} - {} )\n", &host, &task.range.start, &task.range.end);
                      //     client.send_job_event(Some(host.clone()), JobEvent::Render(task)).await;
                      // }
                  }
              }
               */
        }
    }

    async fn handle_blender_command(&mut self, action: BlenderAction) {
        match action {
            BlenderAction::Add(blender) => {
                let Ok(blender) = Blender::from_executable(&blender) else {
                    eprintln!("Invalid blender file path! {blender:?}");
                    return;
                };

                if let Err(e) = self.manager.add_blender(&blender) {
                    eprintln!("Unable to append existing blender to manager! {e:?}");
                    return;
                }
            }
            BlenderAction::List(mut sender, flags) => {
                let mut versions = Vec::new();

                match flags {
                    QueryMode::Local => {
                        let config = self.manager.get_config();
                        let mut localblenders = config
                            .get_blenders()
                            .iter()
                            .map(|b| BlenderQuery {
                                version: b.get_version().to_owned(),
                                origin: Origin::Local(b.get_executable().into()),
                            })
                            .collect::<Vec<BlenderQuery>>();
                        versions.append(&mut localblenders);
                    }
                    QueryMode::Remote => {
                        // then display the rest of the download list
                        // TODO: Figure out why fetch_download_list() takes awhile to query the data.
                        // I expect the cache should fetch the info and provide that information rather than querying the internet
                        // everytime this function is called.
                        let mut item = self.manager.get_online_version().iter().fold(
                            Vec::new(),
                            |mut map, (url, version)| {
                                let item = BlenderQuery {
                                    version: version.clone(),
                                    origin: Origin::Online(url.clone()),
                                };
                                map.push(item);
                                map
                            },
                        );
                        versions.append(&mut item);
                    }
                    QueryMode::Both => {
                        // TODO: Find a way to recycle the bits of code above instead of duplicating code again.
                    }
                };

                // send the collective list result back
                if let Err(e) = sender.send(Some(versions)).await {
                    eprintln!("Fail to send back list of blenders to caller! {e:?}");
                }
            }
            BlenderAction::Get(version, mut sender) => {
                let result = self.manager.fetch_blender(&version);
                match result {
                    Ok(blender) => {
                        if let Err(e) = sender.send(Some(blender)).await {
                            eprintln!("Fail to send result back to caller! {e:?}");
                        }
                    }
                    Err(e) => {
                        eprintln!("Fail to fetch blender! {e:?}");
                        let _ = sender.send(None);
                    }
                };
            }
            // severe connection - remove the entry from database, but do not touch the installation
            BlenderAction::Disconnect(blender) => {
                if let Err(e) = self.manager.remove_blender(&blender) {
                    eprintln!("Unable to disconnect blender: {e:?}");
                }
            }
            // uninstall blender from local machine
            BlenderAction::Remove(_blender) => {
                todo!("Need to do some unit test before you can use this feature...");
                // self.manager.delete_blender(&blender);
            }
        }
    }

    // TODO: What exactly is this? Is this command received via network/
    // Not being called anywhere from this program.
    /*
       async fn handle_worker_command(&mut self, worker_action: WorkerAction) {
           match worker_action {
               WorkerAction::Get(mut sender) => {
                   // TODO: rework this function a bit?
                   let result = sender.send(self.worker_store.get_worker().await).await;
                   if let Err(e) = result {
                       eprintln!("Unable to get worker!: {e:?}");
                   }
               }
               WorkerAction::List(mut _sender) => {
                   // let result = sender
                   //     .send(self.worker_store.list_worker().await.ok())
                   //     .await;
                   // if let Err(e) = result {
                   //     eprintln!("Unable to send list of workers: {e:?}");
                   // }
               }
           }
       }
    */

    /// Launch Tauri app.
    /// In this state, we rely on UI events and events that user pressed to invoke backend services.
    /// All of the code here should be front facing only. Do not interface backend services directly!
    /// TODO: Impl mpsc channels to receive UI command enumerations.
    pub async fn run(
        self,
        // mut client: NetworkController, // mut _event_receiver: Receiver<Event>,
    ) -> Result<(), BlendFarmError> {
        // this channel is used to send command to the network, and receive network notification back.
        let (event, mut _command) = mpsc::channel(32);
        let app_state = AppService::new(event, Arc::new(parking_lot::Mutex::new(self.manager)));
        let mut_app_state = Mutex::new(app_state);

        // at the start of this program, I need to broadcast existing project file before the rest of the command hooks.
        // This way, any job pending would have the file already available to distribute across the network.

        // we send the sender to the tauri builder - which will send commands to "from_ui".
        let app = Self::init_tauri_plugins(tauri::Builder::default())
            .invoke_handler(tauri::generate_handler![
                index,
                open_path,
                open_dir,
                select_directory,
                select_file,
                create_job,
                delete_job,
                get_job_detail,
                setting_page,
                edit_settings,
                get_settings,
                update_settings,
                open_dialog_for_blend_file,
                available_versions,
                // list_workers,
                list_jobs,
                // get_worker,
                update_output_field,
                add_blender_installation,
                install_from_internet,
                list_blender_installed,
                disconnect_blender_installation,
                delete_blender,
            ])
            .manage(mut_app_state)
            .build(tauri::generate_context!("tauri.conf.json"))
            .expect("Fail to build tauri app - Is there an active display session running?");

        // background thread to handle network process
        // Could this be treated as mailbox?
        // spawn(async move {
        //     loop {
        //         select! {
        //             msg = command.select_next_some() => self.handle_command(&mut client, msg).await
        //             // Some(event) = event_receiver.next() => self.handle_net_event(&mut client, event).await,
        //         }
        //     }
        // });

        app.run(|_, _| {});
        Ok(())
    }

    async fn handle_setting_command(&mut self, setting_action: SettingsAction) {
        match setting_action {
            SettingsAction::Get(sender) => {
                if let Err(e) = sender.send(self.settings.clone()) {
                    eprintln!("Fail to send to invoker! {e:?}");
                }
            }
            SettingsAction::Update(new_settings) => {
                self.settings = new_settings;
                if let Err(e) = self.settings.save() {
                    eprintln!("Unable to save settings! {e:?}");
                }
            }
        }
    }

    // command received from UI
    async fn handle_command(&mut self, client: &mut NetworkController, cmd: UiCommand) {
        // println!("Received command from UI: {cmd:?}");
        match cmd {
            // could this be used as a trait?
            UiCommand::Blender(blender_action) => self.handle_blender_command(blender_action).await,
            UiCommand::Settings(setting_action) => {
                self.handle_setting_command(setting_action).await
            }
            UiCommand::Job(job_action) => self.handle_job_command(job_action, client).await,
            // UiCommand::Worker(worker_action) => self.handle_worker_command(worker_action).await,
            UiCommand::UploadFile(path) => {
                // this is design to notify the network controller to start advertise provided file path
                // if let Some(file_name) = path.file_name().and_then(|file| file.to_str()) {
                //     client.start_providing(file_name.to_owned()).await;
                // }
                if let Err(e) = client.send(&path).await {
                    eprintln!("Unable to send {:?}! {:?}", path, e);
                }
            }
        }
    }

    /*
        // handle job update conditions for tauri_app side
        async fn handle_job_update(&mut self, _client: &mut NetworkController, event: JobEvent) {
            match event {
                // when we receive a completed image, send a notification to the host and update job index to obtain the latest render image.
                JobEvent::AskForCompletedJobFrameList(_) => {
                    // this is reserved for the host side of the app to send out. We do not process this data here.
                    // only client should receive this notification, host will ignore this.
                }
                JobEvent::ImageCompletedList { job_id, files } => {
                    // first thing first, check and see if this job id matches what we have in our database.
                    // if it doesn't then we ignore this request and move on.
                    let result = self.job_store.get_job(&job_id).await;

                    if result.is_err() {
                        return; // stop here. do not proceed forward. We do not care.
                    }

                    // not that we have the job, we need to fetch for our existing files that we have completed
                    // We received a list of files from the client. We will run and compare this list to our local machine
                    // let local =

                    // if we do not have the file locally, we will ask for the image from the provided node.
                    // In this case, we do not care who have the node, we will send out a signal stating I need this file.
                    // the node that receive the signal will message back.

                    for file in files {
                        println!("file: {file}");
                    }
                }
                // we received a job event that a node have finish rendering an image.
                // We now need to make sure our output destination exist and valid.
                // Afterward, we should try to fetch the file from that caller.
                JobEvent::ImageCompleted {
                    job_id,
                    frame: _, ..
                    // file_name,
                } => {
                    // first and check to see if the job id belongs to us.
                    // if it does, then proceed to download the image if we have not already done so.

                    // create a destination with respective job id path.
                    let destination = self.settings.render_dir.join(job_id.to_string());
                    if let Err(e) = async_std::fs::create_dir_all(destination.clone()).await {
                        println!("Issue creating temp job directory! {e:?}");
                    }

                    // match Self::handle_get_file(client, &file_name, &destination).await {
                    //     // Fetch the completed image file from the network
                    //     Ok(file) => {
                    //         println!("File stored at {file:?}");

                    //         /*  send update to ui
                    //         let handle = app_handle.write().await;
                    //         if let Err(e) = handle.emit(
                    //             "frame_update",
                    //             FrameUpdatePayload {
                    //                 id,
                    //                 frame,
                    //                 file_name: file_name.clone(),
                    //             },
                    //         ) {
                    //             eprintln!("Unable to send emit to app handler\n{e:?}");
                    //         }
                    //         */
                    //         // if let Err(e) = handle.emit("job_image_complete", (job_id, frame, file)) {
                    //         //     eprintln!("Fail to publish image completion emit to front end! {e:?}");
                    //         // }
                    //     }
                    //     Err(e) => {
                    //         eprintln!("Failed to fetch the file from peers!\n{:?}", e);
                    //     }
                    // }
                }
                // when a task is complete, check the poll for next available job queue?
                JobEvent::TicketComplete(job_id, frame) => {
                    println!("A node have completed frame {frame} for job id {job_id}");
                    // I don't understand why I got the frame?
                }

                // TODO: how do we handle error from node? What kind of errors are we expecting here and what can the host do about it?
                JobEvent::Error(job_error) => {
                    todo!("See how this can be replicated? {job_error:?}")
                }

                // send a render job
                JobEvent::Render(..) => {
                    // if we have a local client up and running, we should just communicate it directly. This will help setup the output correctly.
                    // TODO: Host should try to communicate local client
                    println!(
                        "Host received a Render Job - Contact client and provide info about this job. Read on how Rust micromange services?"
                    );
                }
                // Not in used?
                JobEvent::RequestTask => {
                    // a node is requesting task.
                    todo!(
                        "Where is this being called from? I tried looking up reference and found this to be the only place used"
                    );
                    // let jobs = self.job_store.list_all().await.expect("Should have jobs?");
                    // if let Some(job) = jobs.first() {
                    //     // how do I reply back for this task then?
                    //     // use the peer_id_string.
                    //     match job.item.clone().generate_task(job.id) {
                    //         Some(task) => {
                    //             let event = JobEvent::Render(peer_id_str, task);
                    //             client.send_job_event(event).await;
                    //         }
                    //         None => return,
                    //     }
                    // }
                }
                // this will soon go away
                JobEvent::Failed(msg) => {
                    eprintln!("Job failed! {msg}");
                }
                JobEvent::Remove(_) => {
                    // Should I do anything on the manager side? Shouldn't matter at this point?
                }
            }
        }

        // commands received from network
        async fn handle_net_event(&mut self, _client: &mut NetworkController, event: Event) {
            match event {
                // A node was recently discovered from the network.
                // Event::Discovered(..) => {
                //     // Here should try to join the topic hash before sending message out in case it doesn't work?
                //     let multiaddr = client.get_multiaddr().clone();
                //     // TODO: Remove ComputerSpec.
                //     let spec = ComputerSpec::new();
                //     // We replied back to the discovered node "Hello, this is my specs, so call me maybe?"
                //     let server_status = ServerEvent::Online(multiaddr, spec);
                //     client.send_broadcast_message(server_status).await
                // }
                // a network sent us a inbound request - reply back with the file data in channel.
                // yeah I wonder why we can't move this inside network class?
                Event::InboundRequest { /*request, channel*/ .. } => {
                    eprintln!("Reached Inbound Request, but currently disable for network rework implementation");
                    // TODO: Check this out later somehow?
                    // Self::handle_inbound_request(client, request, channel).await
                }
                // Listen to what the server update are happening on the network.
                // Event::ServerStatus(event) => self.handle_server_status(client, event).await,
                // Event::JobUpdate(update) => self.handle_job_update(client, update).await,
                // Event::ReceivedFileData(..) => todo!(),
            }
        }

        async fn handle_server_status(&mut self, _client: &mut NetworkController, event: ServerEvent) {
            match event {
                // a node introduce themselves upon your discovery.
                // why did I not receive this?
                ServerEvent::Online(mut peer_addr, spec) => {
                    let name = &spec.host;
                    println!("[{}] {name} is online (May be busy).", &peer_addr);
                    // TODO: We could send this information to the front end?
                    // We'll tag this node as a worker.
                    let last = peer_addr.pop();
                    if let Some(Protocol::P2p(peer_id)) = last {
                        // If we haven't previously met...
                        if self.peers.contains_key(&peer_id) {
                            return;
                        }

                        let worker = Worker::new(peer_id.clone(), spec.clone());

                        // append new worker to database store
                        if let Err(e) = self.worker_store.add_worker(worker).await {
                            eprintln!("Error adding worker to database! {e:?}");
                        }

                        self.peers.insert(peer_id, spec);
                        // let handle = app_handle.write().await;

                        // emit a signal to query the data.
                        // TODO: See how this can be done: https://github.com/ChristianPavilonis/tauri-htmx-extension
                        // let _ = handle.emit("worker_update");
                    }
                }
                ServerEvent::Joined(peer_id) => {
                    println!("A peer [{:?}] has joined the channel", peer_id);
                }
                ServerEvent::NewTickets(_) => {
                    // I'm not sure why someone ask us to do the work from tauri app???
                    println!(
                        "I want you to contact the developer and explain why you want the client facing app receive a new ticket job?"
                    );
                }

                ServerEvent::RequestTicket() => {
                    // How do I check my job and see if I have any pending tickets/pending jobs to work on?
                    let _query = match self.job_store.list_all().await {
                        Ok(list) => list.iter().fold(None, |result, item| {
                            if result.is_some() {
                                return result;
                            }

                            // now how do I know if the job is completed or not?
                            let (start, end) = &item.item.get_range();
                            match Ticket::from(item.clone(), start.clone(), end.clone()) {
                                Ok(task) => Some(task),
                                Err(e) => {
                                    println!("Unable to make task? {e:?}");
                                    None
                                }
                            }
                        }),
                        _ => return (),
                    };

                    // TODO: Do this later until we get a working network state
                    // if let Some(ticket) = query {
                    //     client
                    //         .send_broadcast_message(ServerEvent::NewTickets(ticket))
                    //         .await;
                    // }
                }
                ServerEvent::ImageComplete(job_id, frame) => {
                    println!("Completed frame {frame} for job ID \"{job_id}\"!");
                    // here we then check and see if we have the image stored locally.
                    // If it doesn't exist, we should fetch the image from the given multiaddr.
                    // client.file_service(FileCommand::RequestFile { peer_id: (), file_name: (), sender: () })
                    // we then ask for the image
                }
                ServerEvent::RequestJobInfo(job_id) => {
                    println!("A node is requesting job information that matches id {job_id}");
                    // a node is asking for job information that matches this target id
                }
                ServerEvent::RemoveJob(job_id) => {
                    // received a signal to remove target job id.
                    println!("Received orders to remove job that matches id {job_id}");
                }
                // concerning - this String could be anything?
                // TODO: Find a better way to get around this.
                ServerEvent::Disconnected { peer_id, reason } => {
                    if let Some(msg) = reason {
                        eprintln!("Node disconnected with reason!\n {msg}");
                    }

                    // So the main issue is that there's no way to identify by the machine id?
                    let peer_id = PeerId::from_str(&peer_id).expect("Received invalid peer_id string!");

                    // probably best to mark the node "inactive" instead?
                    if let Err(e) = self.worker_store.delete_worker(&peer_id).await {
                        eprintln!("Error deleting worker from database! {e:?}");
                    }

                    self.peers.remove(&peer_id);
                }
                // this is the same as saying down in the garbage disposal. Anything goes here. Do not trust data source here!
                ServerEvent::BlenderStatus(blend_event) => {
                    println!("Blender Status Received: {blend_event:?}")
                }
            };
        }
    */
}

#[cfg(test)]
mod tests {
    // use blender::models::blender_config::BlenderConfig;
    // use blender_rs::manager::tests::mock_manager;
    use crate::services::data_store::sqlite_job_store::tests::get_sqlite_pool;
    // use super::*;

    #[tokio::test]
    async fn assure_get_sqlite_conn_success() {
        let pool = get_sqlite_pool().await;
        assert!(!pool.is_closed());
        pool.close().await;
        assert!(pool.is_closed());
    }

    // async fn get_mockup_config() -> BlenderConfig {
    //     todo!("Implement a mock up unit test for this blender config");
    // }

    /*
    #[tokio::test]
    async fn clear_workers_success() {
        let pool = get_sqlite_conn().await;
        // let config = get_mockup_config().await;
        let manager = mock_manager();
        let app = TauriApp::new(manager, &pool);

        let app = app.clear_workers_collection().await;
        assert!(
            app.worker_store
                .list_worker()
                .await
                .is_ok_and(|f| f.iter().count() == 0)
        );
    }
    */
}
