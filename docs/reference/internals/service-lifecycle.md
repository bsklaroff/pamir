# Service lifecycle

pamird, the relay, and the registry each run as a systemd service. The `pamir-service-lifecycle`
crate holds what they have in common as services: the event loop, job threads, locked memory,
systemd's readiness and watchdog, signals, logging, the watching of a directory, and the sockets
that connect the services. It also has five smaller parts:

- `paths`: the paths of the directories and sockets that the services share
- `Clock`: the time of day, which a test can move
- `Backoff`: the wait before trying again something that failed, which doubles with each failure up
  to a limit, and starts over after a success
- `LogLimit`: a limit on [repeated warnings](#repeated-warnings)
- `directories`: making a directory with a given owner and mode

netshim does not depend on the crate. It runs in a pod, where there is no systemd and no lock, and
its crates are kept few.

## The event loop

A service runs one event loop on one thread: tokio's current-thread runtime, built by the `run`
module. Every task of the service runs on that thread, so a service keeps its state there without
a lock.

The loop runs these tasks:

| Task | Does |
|---|---|
| the service's own future | the service's work; `run` drives it, and ends the service once it returns |
| the notifier | sends systemd its words, `WATCHDOG=1` among them ([Notifications](#notifications)) |
| the signal task | waits for `SIGTERM` and `SIGINT`, asks the service to stop at the first, and ends the process at a second ([Stopping](#stopping)) |
| tasks the service spawns | the service's own concurrent work, such as a task for each connection a server takes ([pamird's tasks](pamird.md#tasks)) |

tokio's I/O and time drivers are not tasks: the loop runs them when no task is ready.

Work that would make the loop wait goes to a named `JobThread` instead: a task hands the thread a
job with `JobThread::hand`, which queues it and returns at once ([Job threads](#job-threads)). Such
work never goes to tokio's pool for blocking calls. `clippy.toml` refuses `spawn_blocking` and
`lookup_host`, which start work in that pool.

## Job threads

A service runs work that would make the loop wait, such as a database's commits, on a job thread.
`Threads::start_thread`, on the service's `Service`, starts one, with a name and a 256 KiB stack,
and gives the loop a `JobThread` and the thread its `Jobs`:

| Call | Does |
|---|---|
| `JobThread::hand` | hands the thread a job, and never waits |
| `JobThread::clone` | another handle on the same thread, for a second task that hands it jobs |
| `Jobs` as an iterator | each job in turn, waiting for the next, until `run` has ended the thread and no job is left |
| `Jobs::waiting` | the next job already in the queue, or none, without waiting for one |

A database's job thread uses `Jobs::waiting` to share a commit: it takes a job, takes the others
waiting in the queue, and stores them in one commit ([Database](database.md)).

Under the [lock on memory](#locked-memory) a thread's whole stack is resident from its start, so
each thread has 256 KiB, where Rust's default is 2 MiB. What a thread allocates and frees also
stays locked, at the largest its heap has been, so a thread keeps its buffers and uses them again.

## Locked memory

A service locks all of its memory in RAM, so that a machine short of memory never makes it wait for
its own pages to be read back in. Such a wait stalls whatever the service is doing, every call and
connection it serves, and a long one misses the watchdog.

Each service takes the lock itself as it starts, with `mlockall`. The kernel holds the lock to the
process's limit on locked memory, which systemd sets from the unit's `LimitMEMLOCK=`, so each of
the three units sets `LimitMEMLOCK=infinity`. Under a finite limit, glibc's `malloc` runs hundreds
of times slower, and the service fails once its memory passes the limit. So a service refuses to
start when its limit on locked memory is finite.

A test sets `PAMIR_SKIP_MEMORY_LOCK=1` to run a service unlocked, since only root can raise the
limit on locked memory.

## systemd

### The units

Each of the three systemd units, `pamird.service`, `pamir-relay.service`, and
`pamir-registry.service`, must set every setting below, since `pamir-service-lifecycle` depends on
them. The units are in `systemd/`, and [install](../installer.md) writes them.

| Setting | Why |
|---|---|
| `Type=notify` | systemd counts the service started once it says it is ready |
| `WatchdogSec=10` | systemd restarts a service whose loop has not answered for 10 seconds |
| `Restart=always` | systemd restarts a service no matter what ended it, including the watchdog |
| `TimeoutStopSec=10` | systemd sends `SIGKILL` to a service that has not exited 10 seconds after `SIGTERM` |
| `LimitMEMLOCK=infinity` | the service locks all of its memory |
| `Environment=MALLOC_ARENA_MAX=` | the most malloc arenas glibc makes for the service: one for the event loop and one for each job thread, so four for [pamird](pamird.md#job-threads), two for the relay, and one for the registry |

### Environment variables

systemd adds these variables to each service's environment:

| Variable | systemd sets it for | It holds |
|---|---|---|
| `NOTIFY_SOCKET` | `Type=notify` | the socket the service sends its words on |
| `WATCHDOG_USEC` | `WatchdogSec=` | the watchdog's interval, in microseconds |
| `WATCHDOG_PID` | `WatchdogSec=` | the process the watchdog expects its word from, the service's main process |
| `JOURNAL_STREAM` | `StandardError=journal`, the default | the device and inode of the journal's socket, which systemd connects to the service's standard error ([The journal](#the-journal)) |

A service runs without these variables, as it does during tests that run without systemd: with no
`NOTIFY_SOCKET` it sends systemd nothing, and with no `WATCHDOG_USEC` it has no watchdog. A variable
that is set but cannot be used fails the start, such as a `NOTIFY_SOCKET` that cannot be connected.
systemd would otherwise end the service for never saying it is ready.

### Notifications

A service sends systemd three words, each a datagram of text on the socket `NOTIFY_SOCKET` names.

| Word | Sent |
|---|---|
| `READY=1` | when the service calls `Service::ready`, once |
| `WATCHDOG=1` | at half the interval in `WATCHDOG_USEC`, from the event loop, where `WATCHDOG_PID` is unset or names this process |
| `STOPPING=1` | at the first signal to stop |

`READY=1` tells systemd that the service has started. Until then, systemd holds back every unit
ordered after it with `After=`: the relay's and the registry's units name `pamird.service`, so they
start once pamird has finished its start and sent `READY=1`.

Only the event loop sends `WATCHDOG=1`. A loop that hangs sends nothing, and systemd restarts the
service. A job thread is not under the watchdog, since the event loop goes on while a thread waits
on a disk.

## Stopping

Each service must return once an external stop is asked for. `Stop::requested` is a future that
completes at that point, and a service awaits it alongside its own work, which goes on running
until then.

An external stop is a `SIGTERM`, which systemd sends to stop a service, or a `SIGINT`, which Ctrl-C
sends at a terminal. The signal task listens for both. At the first one, the service stops in this
order:

1. It sends systemd `STOPPING=1`, logs the signal at `info`, and completes the future of
   `Stop::requested`.
2. The service's future, which was awaiting the completion of `Stop::requested`, returns.
3. `run` closes each job thread's queue. Each thread finishes the jobs already in its queue and
   ends, and `run` waits for every thread.
4. The process exits with status 0.

A second signal ends the process at once, with status 1, discarding running job threads.

An error, from the service's future or from a step of its start, is logged at `error`, and the
process exits with status 1. Arguments that `clap` refuses end the process with status 2, before
`run` starts.

A panic or a missed watchdog ends the process by `SIGABRT`, with no exit status: the panic hook
aborts the process, and systemd sends `SIGABRT` to a service that stops answering the watchdog.

## Logging

Pamir's crates log through `tracing`'s macros, and `run` gives `tracing-subscriber` the lines to
write. A line is in `tracing-subscriber`'s stock format, with no time and no color, on standard
error:

```text
 WARN pamir_service_lifecycle::run: memory is not locked, as PAMIR_SKIP_MEMORY_LOCK asks, for a test
 INFO pamir_registry: started version="0.0.0"
 INFO pamir_registry: ready
 INFO pamir_service_lifecycle::stop: stopping, asked by SIGTERM
```

### The level

`PAMIR_LOG` holds the filter, in `tracing-subscriber`'s own syntax, read once at the start. A
drop-in sets it for a unit, and a restart is the way to change it.

| `PAMIR_LOG` | Lines written |
|---|---|
| unset | `info` and above, from every crate |
| `debug` | `debug` and above, from every crate |
| `pamir=debug` | `debug` and above, from Pamir's crates alone, since a target matches by how it begins |
| `info,h2=debug` | `info` and above, and `h2`'s at `debug` |

A filter that does not parse fails the start. A bare word that is not a level, such as `warning`, is
refused too: `tracing-subscriber` would read it as a crate's name, and turn every other crate off.

### The journal

A unit's standard error is a stream to the journal. systemd names that stream's device and inode in
`JOURNAL_STREAM`, and `log::form` compares them with standard error's to verify the stream is the
journal's. Lines reach standard error through Pamir's own writer, `StandardError`, which does three
things to each line when standard error is the journal's stream:

- **It puts the journal's priority before the line**, as the prefix systemd reads. So
  `journalctl -p warning` finds a service's warnings and its errors.
- **It writes a newline within the line as `\n`, and a NUL as `\0`.** journald ends a line at
  either, and reads a priority from the start of every line, so a newline in a caller's text would
  otherwise start a line with a priority of the caller's choosing. journald also cuts a line past
  its `LineMax=`, 48 KiB unless the host says otherwise, and reads a priority at the start of the
  rest. The writer does not guard that, since no line of Pamir's carries that much of another's
  text.
- **It sends without waiting.** Each line goes out in one send that returns at once where the
  stream is full (`MSG_DONTWAIT`). A line the stream has no room for is dropped and counted, and
  the count is logged at `warn` once a line gets through. This keeps a stalled journal from
  stalling the event loop.

The writer uses standard error and not the journal's own socket. Each unit's stream to the journal
has a socket buffer of its own, about 208 KiB by default, so only the service's own lines can fill
it. The journal's socket is one queue of datagrams for the whole host, 512 on a typical host, so
another program that floods the journal would fill it, and Pamir's log lines would be dropped.

### Repeated warnings

A faulty or hostile relay could fill pamird's log by causing the same warning over and over. So a
warning that the relay can cause is logged at most once a minute. The code that logs it asks a
`LogLimit` first, and adds the number of times it was held back since the last one, as `held`.

The libraries that carry a connection log warnings of their own, such as `h2` for an HTTP/2 frame it
did not expect. `StandardError` applies the same limit to every line at `info` or above from a crate
that is not Pamir's, and writes the number held back as a line of its own.

journald also limits each service, by default to 10,000 lines in 30 seconds. Past that it drops
every line of the service, including those that explain the problem.

## Watching a directory

`Watch` is one inotify instance, on the loop. `Watch::add` watches a directory, and `Watch::next`
waits for what to look at:

| `Look` | When | The service |
|---|---|---|
| `All` | the directory was just added, or the kernel's queue overflowed | looks at everything in the directory |
| `Name` | a file was moved into place, moved away, or removed, or, where `Also::Written` was asked for, written in place | looks at that one file, which is there or is gone |
| `Gone` | the directory itself was removed, moved away, or unmounted, and is watched no more | decides what to do now that the directory is gone |

The kernel reports a directory gone only once nothing holds it open. A `Watch` holds no descriptor
of the directory, so it always learns when the directory goes.

## Sockets

pamird tells the relay and the registry what to do over a connection to each. The relay and the
registry connect to a socket of pamird's, and pamird then makes calls on that connection
([Relay API](relay-api.md)). The `socket` module holds the functions for both ends.

pamird uses these:

| Function | Does |
|---|---|
| `bind` | makes a socket with a given mode and group |
| `accept` | waits for the next connection to a socket |
| `hold_one` | keeps the latest connection to a socket, and closes the one before it |

`bind` makes the socket under its name with `.new` after it, and then renames it into place. A
service therefore never finds the socket with the wrong mode, and the rename tells a service that is
waiting that pamird has started.

`Dialer` is for the relay and the registry, which do not use it yet. It connects:

- when the service starts
- when pamird's socket is renamed into place
- as soon as the connection ends

If the new connection ends too, `Dialer` waits one second, and doubles the wait each time, up to a
minute. If there is no pamird to connect to, it waits for the socket to be renamed into place, and
does not poll.

## Testing

A test that starts a service sets `PAMIR_SKIP_MEMORY_LOCK=1`, since only root can raise the limit
on locked memory. `pamir`'s integration tests stand in for systemd with a datagram socket in a
temporary directory, named in `NOTIFY_SOCKET`, and read each word a service sends. They give a
service one end of a socket pair as its standard error, named in `JOURNAL_STREAM`, to read its
lines as the journal would.

Another crate's test starts a job thread with `TestThreads`, under the crate's `test-threads`
feature, since only `run` makes a `Service`. `TestThreads::finish` closes the threads' queues as
`run` does, and waits for them. A thread it starts gets the test's subscriber, so the test reads
what the thread logs. `deny-shipped.toml` keeps the feature out of every program Pamir ships.

`just test-services` runs the system tests, which start the built `pamir` as transient units of
the user's own systemd. They show that systemd counts a service started once it is ready, that a
stop systemd asks for ends in success, and that a service frozen in place is ended by the watchdog
and restarted.
