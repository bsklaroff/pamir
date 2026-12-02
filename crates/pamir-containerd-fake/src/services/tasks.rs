//! Tasks: a container's running process.
//!
//! Nothing runs. A task is a state a test moves: a call makes it and starts
//! it, and the fake's handle ends it, as a program ends by itself.

use pamir_containerd::api::containerd::{
    events::TaskExit,
    services::tasks::v1::{
        CheckpointTaskRequest, CheckpointTaskResponse, CloseIoRequest, CreateTaskRequest,
        CreateTaskResponse, DeleteProcessRequest, DeleteResponse, DeleteTaskRequest,
        ExecProcessRequest, GetRequest, GetResponse, KillRequest, ListPidsRequest,
        ListPidsResponse, ListTasksRequest, ListTasksResponse, MetricsRequest, MetricsResponse,
        PauseTaskRequest, ResizePtyRequest, ResumeTaskRequest, StartRequest, StartResponse,
        UpdateTaskRequest, WaitRequest, WaitResponse, tasks_server::Tasks,
    },
    v1::types::{Process, Status as ProcessStatus},
};
use tonic::{Request, Response, Status, async_trait};

use super::Service;
use crate::state::{Namespace, State, Task, go_quote, unserved};

/// Refuses a call on a container whose record is gone, as containerd's
/// container store refuses it (containerd's source,
/// `core/metadata/containers.go`).
fn container_found(
    namespace: &Namespace,
    namespace_name: &str,
    container: &str,
) -> Result<(), Status> {
    if namespace.containers.contains_key(container) {
        Ok(())
    } else {
        Err(Status::not_found(format!(
            "container {quoted_container} in namespace {quoted_namespace_name}: not found",
            quoted_container = go_quote(container),
            quoted_namespace_name = go_quote(namespace_name)
        )))
    }
}

/// Finds a container's task. containerd looks the container's record up
/// first for every call on a task (containerd's source,
/// `plugins/services/tasks/local.go`).
pub(crate) fn task<'a>(
    namespace: &'a mut Namespace,
    namespace_name: &str,
    container: &str,
) -> Result<&'a mut Task, Status> {
    container_found(namespace, namespace_name, container)?;
    namespace
        .tasks
        .get_mut(container)
        .ok_or_else(|| Status::not_found(format!("task {container} not found")))
}

/// A refusal from the shim. The shim's error carries none of containerd's
/// codes, so the answer's code is `Unknown` (containerd's source,
/// `cmd/containerd-shim-runc-v2/process/init_state.go`). containerd puts
/// `failed to delete task:` before a refused delete
/// (`core/runtime/v2/task_manager.go`).
fn shim_refusal(message: &str) -> Status {
    Status::unknown(message)
}

/// Ends a task with a status and publishes its exit, as a shim does. A task
/// that has already ended is left as it ended.
pub(crate) fn exit(
    state: &mut State,
    namespace_name: &str,
    container: &str,
    exit_status: u32,
) -> Result<(), Status> {
    let exited_at = state.now();
    let task = task(
        state.namespace_mut(namespace_name),
        namespace_name,
        container,
    )?;
    match task.status {
        ProcessStatus::Stopped => return Ok(()),
        ProcessStatus::Unknown
        | ProcessStatus::Created
        | ProcessStatus::Running
        | ProcessStatus::Paused
        | ProcessStatus::Pausing => {}
    }
    task.status = ProcessStatus::Stopped;
    task.exit_status = exit_status;
    task.exited_at = Some(exited_at);
    let event = TaskExit {
        container_id: container.to_owned(),
        id: container.to_owned(),
        pid: task.pid,
        exit_status,
        exited_at: task.exited_at,
    };
    state.publish_message(
        namespace_name,
        "/tasks/exit",
        "containerd.events.TaskExit",
        &event,
    );
    Ok(())
}

#[async_trait]
impl Tasks for Service {
    async fn create(
        &self,
        request: Request<CreateTaskRequest>,
    ) -> Result<Response<CreateTaskResponse>, Status> {
        let called = self.0.enter(&request);
        let namespace_name = called.namespace()?;
        let container = request.into_inner().container_id;
        let mut state = self.0.lock();
        let pid = state.next_pid();
        let namespace = state.namespace_mut(namespace_name);
        container_found(namespace, namespace_name, &container)?;
        if namespace.tasks.contains_key(&container) {
            return Err(Status::already_exists(format!(
                "task {container}: already exists"
            )));
        }
        namespace.tasks.insert(
            container.clone(),
            Task {
                pid,
                status: ProcessStatus::Created,
                exit_status: 0,
                exited_at: None,
            },
        );
        Ok(Response::new(CreateTaskResponse {
            container_id: container,
            pid,
        }))
    }

    async fn start(
        &self,
        request: Request<StartRequest>,
    ) -> Result<Response<StartResponse>, Status> {
        let called = self.0.enter(&request);
        let namespace_name = called.namespace()?;
        let container = request.into_inner().container_id;
        let mut state = self.0.lock();
        let task = task(
            state.namespace_mut(namespace_name),
            namespace_name,
            &container,
        )?;
        match task.status {
            ProcessStatus::Created => {}
            ProcessStatus::Running
            | ProcessStatus::Stopped
            | ProcessStatus::Unknown
            | ProcessStatus::Paused
            | ProcessStatus::Pausing => {
                return Err(Status::unimplemented(
                    "the fake starts a created task alone",
                ));
            }
        }
        task.status = ProcessStatus::Running;
        let pid = task.pid;
        Ok(Response::new(StartResponse { pid }))
    }

    /// Deletes a task that is not running. A running one is refused, as
    /// containerd's shim refuses it. containerd answers with the exit alone,
    /// and no id (containerd's source, `plugins/services/tasks/local.go`).
    async fn delete(
        &self,
        request: Request<DeleteTaskRequest>,
    ) -> Result<Response<DeleteResponse>, Status> {
        let called = self.0.enter(&request);
        let namespace_name = called.namespace()?;
        let container = request.into_inner().container_id;
        let mut state = self.0.lock();
        let namespace = state.namespace_mut(namespace_name);
        let ended = task(namespace, namespace_name, &container)?;
        match ended.status {
            ProcessStatus::Created | ProcessStatus::Stopped => {}
            ProcessStatus::Running => {
                return Err(shim_refusal(
                    "failed to delete task: cannot delete a running process",
                ));
            }
            ProcessStatus::Unknown | ProcessStatus::Paused | ProcessStatus::Pausing => {
                return Err(Status::unimplemented("the fake pauses no task"));
            }
        }
        let response = DeleteResponse {
            id: String::new(),
            pid: ended.pid,
            exit_status: ended.exit_status,
            exited_at: ended.exited_at,
        };
        namespace.tasks.remove(&container);
        Ok(Response::new(response))
    }

    async fn delete_process(
        &self,
        _request: Request<DeleteProcessRequest>,
    ) -> Result<Response<DeleteResponse>, Status> {
        unserved()
    }

    async fn get(&self, _request: Request<GetRequest>) -> Result<Response<GetResponse>, Status> {
        unserved()
    }

    /// Lists a namespace's tasks. containerd fills each process's `id`,
    /// and leaves its `container_id` empty (containerd's source,
    /// `plugins/services/tasks/local.go`, `getProcessState`). containerd's
    /// order is random and the fake's sorted, so a test must not depend on
    /// the order. The difference is kept on purpose.
    async fn list(
        &self,
        request: Request<ListTasksRequest>,
    ) -> Result<Response<ListTasksResponse>, Status> {
        let called = self.0.enter(&request);
        let state = self.0.lock();
        let tasks = state
            .namespace(called.namespace()?)
            .into_iter()
            .flat_map(|namespace| &namespace.tasks)
            .map(|(container, task)| Process {
                id: container.clone(),
                pid: task.pid,
                status: task.status.into(),
                exit_status: task.exit_status,
                exited_at: task.exited_at,
                ..Process::default()
            })
            .collect();
        Ok(Response::new(ListTasksResponse { tasks }))
    }

    async fn kill(&self, _request: Request<KillRequest>) -> Result<Response<()>, Status> {
        unserved()
    }

    async fn exec(&self, _request: Request<ExecProcessRequest>) -> Result<Response<()>, Status> {
        unserved()
    }

    async fn resize_pty(
        &self,
        _request: Request<ResizePtyRequest>,
    ) -> Result<Response<()>, Status> {
        unserved()
    }

    async fn close_io(&self, _request: Request<CloseIoRequest>) -> Result<Response<()>, Status> {
        unserved()
    }

    async fn pause(&self, _request: Request<PauseTaskRequest>) -> Result<Response<()>, Status> {
        unserved()
    }

    async fn resume(&self, _request: Request<ResumeTaskRequest>) -> Result<Response<()>, Status> {
        unserved()
    }

    async fn list_pids(
        &self,
        _request: Request<ListPidsRequest>,
    ) -> Result<Response<ListPidsResponse>, Status> {
        unserved()
    }

    async fn checkpoint(
        &self,
        _request: Request<CheckpointTaskRequest>,
    ) -> Result<Response<CheckpointTaskResponse>, Status> {
        unserved()
    }

    async fn update(&self, _request: Request<UpdateTaskRequest>) -> Result<Response<()>, Status> {
        unserved()
    }

    async fn metrics(
        &self,
        _request: Request<MetricsRequest>,
    ) -> Result<Response<MetricsResponse>, Status> {
        unserved()
    }

    async fn wait(&self, _request: Request<WaitRequest>) -> Result<Response<WaitResponse>, Status> {
        unserved()
    }
}
