use crate::{audio, mixer, utils};
use libpulse_binding::{
    context::{
        Context, FlagSet,
        State,
        subscribe::{Facility, InterestMaskSet, Operation},
    },
    mainloop::threaded::Mainloop,
    proplist::Proplist,
};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;

static MONITOR_STARTED: AtomicBool = AtomicBool::new(false);

// Global channel for refresh requests
static REFRESH_CHANNEL: LazyLock<(
    mpsc::UnboundedSender<()>,
    std::sync::Mutex<Option<mpsc::UnboundedReceiver<()>>>,
)> = LazyLock::new(|| {
    let (tx, rx) = mpsc::unbounded_channel();
    (tx, std::sync::Mutex::new(Some(rx)))
});

pub fn start_pulse_monitoring() {
    if MONITOR_STARTED.load(Ordering::Acquire) {
        return; // Already started
    }

    MONITOR_STARTED.store(true, Ordering::Release);

    // Start the refresh processor in tokio runtime
    start_refresh_processor();

    // Start PulseAudio monitoring in a regular thread. If the connection
    // can't be established (e.g. pipewire-pulse not up yet at login) or
    // drops later (audio server restart), retry instead of giving up.
    std::thread::spawn(move || {
        println!("Starting PulseAudio monitoring...");
        let mut delay = std::time::Duration::from_secs(1);
        loop {
            match run_monitor_session() {
                Ok(()) => delay = std::time::Duration::from_secs(1),
                Err(e) => eprintln!("PulseAudio monitoring error: {}", e),
            }
            eprintln!("PulseAudio monitoring stopped, retrying in {:?}", delay);
            std::thread::sleep(delay);
            delay = (delay * 2).min(std::time::Duration::from_secs(10));
            // Resync the UI with whatever changed while we were disconnected.
            let _ = REFRESH_CHANNEL.0.send(());
        }
    });
}

/// Connects to PulseAudio, subscribes to sink/sink-input events and blocks
/// until the connection dies. Returns `Ok(())` if it was connected at some
/// point (so the caller resets its backoff), `Err` if it never got ready.
///
/// Every call on `context` happens with the threaded mainloop's lock held:
/// libpulse is not thread-safe, and touching the context while the mainloop
/// thread is dispatching events races inside `pa_context_connect` — the
/// socket's IO event can fire before its callback is installed, which makes
/// libpulse abort the whole process with
/// `Assertion 'c->callback' failed at pulsecore/socket-client.c`.
fn run_monitor_session() -> Result<(), String> {
    let mut mainloop = Mainloop::new().ok_or("failed to create mainloop")?;

    let mut proplist = Proplist::new().ok_or("failed to create proplist")?;
    let _ = proplist.set_str("application.name", "Volume Controller");

    let mut context = Context::new_with_proplist(&mainloop, "VolumeControllerMonitor", &proplist)
        .ok_or("failed to create context")?;

    let refresh_sender = REFRESH_CHANNEL.0.clone();
    context.set_subscribe_callback(Some(Box::new(move |facility, operation, _index| {
        match (facility, operation) {
            (Some(Facility::SinkInput), Some(Operation::New)) => {
                println!("New audio application detected");
                let _ = refresh_sender.send(());
            }
            (Some(Facility::SinkInput), Some(Operation::Removed)) => {
                println!("Audio application removed");
                let _ = refresh_sender.send(());
            }
            (Some(Facility::SinkInput), Some(Operation::Changed)) => {
                println!("Audio application volume/mute changed");
                let _ = refresh_sender.send(());
            }
            (Some(Facility::Sink), Some(Operation::Changed)) => {
                println!("System sink (main PC audio) volume/mute changed");
                let _ = refresh_sender.send(());
            }
            _ => {}
        }
    })));

    // Same order pa_simple uses: lock, connect, then start the loop thread
    // (it blocks on the lock until we release it).
    mainloop.lock();
    if context.connect(None, FlagSet::NOFLAGS, None).is_err() {
        mainloop.unlock();
        return Err("failed to connect".into());
    }
    if mainloop.start().is_err() {
        mainloop.unlock();
        return Err("failed to start mainloop".into());
    }
    mainloop.unlock();

    let state = |mainloop: &mut Mainloop, context: &Context| {
        mainloop.lock();
        let s = context.get_state();
        mainloop.unlock();
        s
    };

    // Wait for connection
    let result = loop {
        match state(&mut mainloop, &context) {
            State::Ready => break Ok(()),
            State::Failed => break Err("connection failed".to_string()),
            State::Terminated => break Err("connection terminated".to_string()),
            _ => std::thread::sleep(std::time::Duration::from_millis(50)),
        }
    };

    if result.is_ok() {
        mainloop.lock();
        context.subscribe(InterestMaskSet::SINK_INPUT | InterestMaskSet::SINK, |_success| {});
        mainloop.unlock();

        println!("PulseAudio monitoring started successfully");
        // Initial sync, in case apps were already playing before we connected.
        let _ = REFRESH_CHANNEL.0.send(());

        // Keep the context alive until the server goes away.
        while state(&mut mainloop, &context).is_good() {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }

    // Tear down under the lock, then stop the loop thread before the
    // mainloop itself is dropped.
    mainloop.lock();
    context.disconnect();
    drop(context);
    mainloop.unlock();
    mainloop.stop();

    result
}

fn start_refresh_processor() {
    // Take the receiver from the global channel
    let receiver = REFRESH_CHANNEL.1.lock().unwrap().take();

    if let Some(mut receiver) = receiver {
        tokio::spawn(async move {
            loop {
                // Wait for first refresh request
                if receiver.recv().await.is_none() {
                    break;
                }

                // Debounce: wait 100ms and drain all pending refresh requests
                tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

                // Drain any additional refresh requests that came in during debounce period
                while receiver.try_recv().is_ok() {
                    // Just drain them
                }

                println!("Processing debounced refresh request...");
                match refresh_audio_applications().await {
                    Ok(_) => println!("Audio applications refreshed successfully"),
                    Err(e) => eprintln!("Failed to refresh audio applications: {:?}", e),
                }
            }
        });
    }
}

pub async fn refresh_audio_applications() -> Result<(), Box<dyn std::error::Error>> {
    // Get current applications (same logic as manual-detection)
    let applications = {
        let mut audio_system = audio::create();
        audio_system
            .list_applications()
            .map_err(|e| format!("Error fetching applications: {:?}", e))?
    };

    // Get ignored apps list from shared settings
    let ignored_apps = {
        let settings = crate::plugin::SHARED_SETTINGS.lock().await;
        settings.ignored_apps_list.clone()
    };

    // Update mixers and Stream Deck buttons
    mixer::update_mixer_channels(applications, &ignored_apps).await;
    utils::update_stream_deck_buttons().await;

    Ok(())
}
