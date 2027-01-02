//! Take a service replica out of Nginx before its VM is stopped.
//!
//! Stopping a replica VM directly (for example POST /api/vms/{id}/stop) used to
//! kill the guest while public and internal routes still listed it. Nginx retries
//! a failed connection to the dead replica, but a guest that calls its own
//! service through the internal route turns a failed internal hop into an HTTP
//! 502 response. When the public retry for that 502 lands on the dead replica,
//! the client receives the 502. Removing the replica from both routes and
//! letting the old Nginx workers drain before the VM is signalled closes that
//! window.

use super::*;
use firecrab_helper_protocol::pipe::{Operation, ServiceRouteOwner, ServiceRouteRequest, Snapshot};
use std::net::SocketAddr;

fn owner(record: &MicroServiceDeployment) -> ServiceRouteOwner {
    ServiceRouteOwner {
        service_id: record.service_id,
        deployment_id: record.id,
    }
}

fn address(record: &MicroServiceDeployment, vm_id: Uuid) -> Option<SocketAddr> {
    record
        .instances
        .iter()
        .find(|instance| instance.vm_id == vm_id)
        .and_then(|instance| {
            format!("{}:{}", instance.ipv4, record.spec.port)
                .parse::<SocketAddr>()
                .ok()
        })
}

fn host(record: &MicroServiceDeployment) -> String {
    record
        .spec
        .domain
        .clone()
        .unwrap_or_else(|| format!("{}.internal", record.spec.name))
}

async fn inspect(state: &AppState) -> Result<Snapshot, String> {
    state
        .network
        .pipe(Operation::Inspect)
        .await
        .map_err(|_| "Cannot inspect Nginx before stopping a service replica".into())
}

async fn replace(
    state: &AppState,
    record: &MicroServiceDeployment,
    expected: Vec<SocketAddr>,
    next: Vec<SocketAddr>,
) -> Result<(), String> {
    state
        .network
        .pipe(Operation::ManageServiceRoute {
            request: ServiceRouteRequest::Replace {
                expected_owner: owner(record),
                expected_upstreams: expected,
                owner: owner(record),
                host: host(record),
                upstreams: next,
            },
        })
        .await
        .map(|_| ())
        .map_err(|_| "Nginx did not change the replica route".to_owned())
}

/// Remove vm_id from its service's public and internal routes and wait for the
/// previous Nginx workers to drain. Returns Ok(true) when this call changed
/// the routes, Ok(false) when nothing needed changing.
pub(crate) async fn withdraw_before_stop(state: &AppState, vm_id: Uuid) -> Result<bool, String> {
    let store = state.store.clone();
    let Some(record) = database(Uuid::new_v4(), move || {
        store.service_deployment_for_vm(vm_id)
    })
    .await
    .map_err(|_| "Could not read service ownership before stopping a replica".to_owned())?
    else {
        return Ok(false);
    };
    if !matches!(record.phase, ServicePhase::Running | ServicePhase::Degraded)
        || record
            .update
            .as_ref()
            .is_some_and(|update| !update.completed)
        || recovery::pending(&record)
        || !(record.spec.domain.is_some() || record.internal_route_owned)
    {
        return Ok(false);
    }
    let Some(target) = address(&record, vm_id) else {
        return Ok(false);
    };
    let _claim = state.service_mutations.lock().await;
    let snapshot = inspect(state).await?;
    let owned = owner(&record);
    let routes = snapshot
        .config
        .as_ref()
        .map(|config| {
            config
                .routes
                .iter()
                .filter(|route| route.owner.as_ref() == Some(&owned))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let Some(route) = routes
        .iter()
        .find(|route| route.upstreams.contains(&target))
    else {
        return Ok(false);
    };
    let current = route.upstreams.clone();
    let next = current
        .iter()
        .copied()
        .filter(|upstream| *upstream != target)
        .collect::<Vec<_>>();
    let workers = snapshot
        .ingress_workers
        .clone()
        .filter(|workers| !workers.is_empty())
        .ok_or("Cannot verify Nginx workers before stopping a service replica")?;
    let previous = workers
        .iter()
        .map(deploy::routes::worker_key)
        .collect::<Vec<_>>();
    replace(state, &record, current.clone(), next.clone())
        .await
        .map_err(|_| "Nginx did not withdraw the replica before stop; VM retained".to_owned())?;
    if let Err(error) =
        deploy::routes::wait_workers(state, &previous, record.spec.drain_timeout).await
    {
        // The VM is still running, so put it back rather than leave a healthy
        // replica out of traffic.
        if replace(state, &record, next, current).await.is_err() {
            tracing::error!(vm_id = %vm_id, "could not restore replica route after drain failure");
        }
        return Err(error);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firecracker::test_support::{
        SERVE_LOOP, fake_firecracker, process_alive, short_tempdir,
    };
    use crate::handlers::vms::stop_vm;
    use crate::handlers::vms::test_support::{record, seed_vm, test_state_with_binary};
    use crate::service_runtime::deploy::tests::helper;
    use axum::extract::{Path as AxumPath, State};
    use firecrab_api_types::ServiceInstance;
    use std::sync::atomic::Ordering;

    #[tokio::test]
    async fn stopping_a_routed_replica_withdraws_it_before_the_guest_exits() {
        let directory = short_tempdir();
        let root = directory.path();
        // Ignore SIGTERM briefly so the test can observe routing while the
        // guest is still alive. The stop path escalates later if needed.
        let binary = fake_firecracker(
            root,
            &format!(
                "signal.signal(signal.SIGTERM, lambda *_: time.sleep(3) or sys.exit(0)){SERVE_LOOP}"
            ),
        );
        let state = test_state_with_binary(root, binary).await;
        let vm = record("replica", Uuid::new_v4());
        seed_vm(&state, &vm);
        let started = crate::handlers::vms::start_vm(
            State(state.clone()),
            Extension(RequestId(Uuid::new_v4())),
            AxumPath(vm.id.to_string()),
        )
        .await
        .expect("start replica");
        assert_eq!(started.state, VmState::Running);
        let ipv4 = started
            .ipv4
            .clone()
            .expect("started replica has an address");
        let pid = state.processes.lock().unwrap().get(&vm.id).unwrap().pid as i32;

        let deployment = crate::service_runtime::deploy::tests::journal();
        let previous = deployment.update.as_ref().unwrap().previous.clone();
        let mut record = *previous;
        record.phase = ServicePhase::Running;
        record.spec.domain = Some("web.example.com".into());
        record.spec.drain_timeout = 2;
        record.domain_route_owned = true;
        record.internal_route_owned = true;
        record.instances = vec![
            ServiceInstance {
                vm_id: vm.id,
                ipv4: ipv4.clone(),
                host_port: 0,
                state: VmState::Running,
                healthy: true,
            },
            ServiceInstance {
                vm_id: Uuid::new_v4(),
                ipv4: "172.30.0.9".into(),
                host_port: 0,
                state: VmState::Running,
                healthy: true,
            },
        ];
        state
            .store
            .insert_micro_service(&firecrab_api_types::MicroServiceResponse {
                id: record.service_id,
                spec: record.spec.clone(),
            })
            .unwrap();
        state.store.save_service_deployment(&record).unwrap();

        let helper = helper(root, &{
            let mut template = crate::service_runtime::deploy::tests::journal();
            *template.update.as_mut().unwrap().previous = record.clone();
            template
        })
        .await;
        helper.auto_drain.store(true, Ordering::SeqCst);
        {
            let mut config = helper.config.lock().unwrap();
            let target = format!("{ipv4}:{}", record.spec.port)
                .parse::<std::net::SocketAddr>()
                .unwrap();
            let other = format!("172.30.0.9:{}", record.spec.port)
                .parse::<std::net::SocketAddr>()
                .unwrap();
            let owner = ServiceRouteOwner {
                service_id: record.service_id,
                deployment_id: record.id,
            };
            config.routes.clear();
            config.routes.push(firecrab_helper_protocol::pipe::Route {
                service_port: Some(record.spec.port),
                network: None,
                security_group: None,
                host: "web.example.com".into(),
                path_prefix: "/".into(),
                upstreams: vec![target, other],
                owner: Some(owner.clone()),
            });
            let mut private = config.routes[0].clone();
            private.host = format!("{}.internal", record.spec.name);
            private.network = Some(
                serde_json::from_value(serde_json::json!({
                    "micro_network_id": Uuid::new_v4(), "gateway": "172.30.0.1", "prefix": 24
                }))
                .unwrap(),
            );
            config.routes.push(private);
            let _ = owner;
        }
        let mut state = state;
        state.network = helper.client.clone();

        let stop_state = state.clone();
        let stop_id = vm.id.to_string();
        let stop = tokio::spawn(async move {
            stop_vm(
                State(stop_state),
                Extension(RequestId(Uuid::new_v4())),
                AxumPath(stop_id),
            )
            .await
        });

        let target = format!("{ipv4}:{}", record.spec.port)
            .parse::<std::net::SocketAddr>()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut withdrawn_while_alive = false;
        while std::time::Instant::now() < deadline {
            let routes = helper.config.lock().unwrap().routes.clone();
            let still_routed = routes.iter().any(|route| route.upstreams.contains(&target));
            if !still_routed && process_alive(pid) {
                withdrawn_while_alive = true;
                break;
            }
            if stop.is_finished() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let stopped = stop.await.unwrap().expect("stop replica");
        assert_eq!(stopped.state, VmState::Stopped);
        let routes = helper.config.lock().unwrap().routes.clone();
        assert!(
            routes
                .iter()
                .all(|route| !route.upstreams.contains(&target)),
            "stopped replica remained routed: {routes:?}"
        );
        assert!(
            withdrawn_while_alive,
            "replica was still routed while its guest was alive, or was not withdrawn before exit"
        );
        assert_eq!(routes.len(), 2, "public and internal routes stay published");
        assert!(routes.iter().all(|route| route.upstreams.len() == 1));
    }
}
