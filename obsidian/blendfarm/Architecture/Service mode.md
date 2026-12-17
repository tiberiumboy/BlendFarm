The background worker running as a operating system service mode allows the worker to utilize the machine hardware resources to install and run blender, as well as opening communication with other available peers on the network. 

To launch the program, the argument `--service` must be provided in the launch options. This will switch from running the program as graphical user interface (GUI) into a background process where it will maintain network connection and respond request from other service nodes across the network.

Once a ticket is received (from source*), a new thread will spin up to ensure project file exist in the blend files directory (Under the schema of "blend_dir/job_id /file.blend"). 
Next, a call to blender manager to ensure we have the correct target blender version installed and ready to be used. It will first rely on available DHT services on the network to fetch compatible version first before downloading the raw source from the internet. 
Afterward, it will spin up a blender instances to render the provided frames window. 

From this background worker, a receiver channel will produce blender events to subscribers from another service.
