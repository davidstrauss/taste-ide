//! The workspace's resources as one tree, for the console's Resources
//! view: every VM of the pool, every container in it, and each
//! container's image and volumes (David, 2026-12-06: "I'd like
//! 'resources' to be a rich view of the hierarchy"; asked how wide, the
//! whole workspace).
//!
//! Under a VM, each environment's dev container, with what is its own
//! beneath it: its image, its volumes, and its Compose services, each of
//! those with its own image and volumes. Then the files service's keeper,
//! then any other container of the workspace's, then what no container
//! uses: a volume an environment left behind, and the images nothing runs
//! (a build's base, an image a rebuild replaced) under one row of their
//! own, which is where a disk goes that no running thing accounts for.
//!
//! A container is found by the workspace's label, and placed by the
//! others: `taste.env` names a dev container's environment,
//! `taste.env-service` a Compose service's, and `taste.keeper` marks the
//! keeper. It is listed with one `podman inspect` per VM, an image with one
//! `podman images`, and a volume with one `podman volume ls`
//! ([`crate::registry::EnvironmentRegistry::workspace_resources`]); this
//! module is what turns those into rows, and runs nothing.

use std::collections::BTreeMap;

use taste_core::environment::{LABEL_ENV, LABEL_WORKSPACE};

use crate::compose::LABEL_SERVICE_OF;
use crate::supervisor::{ResourceInfo, ResourceKind, UpSince};

/// The keeper's label (`crate::keeper`).
const LABEL_KEEPER: &str = "taste.keeper";
/// Compose's own name for a service, on each of its containers.
const LABEL_COMPOSE_SERVICE: &str = "com.docker.compose.service";

/// The `podman inspect --format` a VM's containers are read with, one
/// line each, tab-separated, the labels last since they are JSON.
pub const INSPECT_FORMAT: &str = "{{.Id}}\t{{.Name}}\t{{.State.Status}}\t{{.State.StartedAt.Unix}}\t{{.ImageName}}\t{{.Image}}\t{{range .Mounts}}{{if eq .Type \"volume\"}}{{.Name}},{{end}}{{end}}\t{{json .Config.Labels}}";

/// The `podman images --format` images are read with.
pub const IMAGES_FORMAT: &str = "{{.ID}}\t{{.Repository}}:{{.Tag}}\t{{.Size}}\t{{.Containers}}";

/// What a row is to the workspace, beyond its podman kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Role {
    Vm,
    /// An environment's own container: where its agent and its shells are.
    Dev,
    /// One of a Compose project's other services, by its name there.
    Service(String),
    /// The files service's keeper.
    Keeper,
    /// A container of the workspace's that is none of those.
    Container,
    Image,
    Volume,
    /// The images no container runs, under one row: a long-lived VM
    /// gathers dozens (a build's base, every image a rebuild replaced).
    Unused,
}

/// One row of the tree, in the order it is drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceRow {
    pub info: ResourceInfo,
    pub role: Role,
    /// How deep it is: a VM is 0.
    pub depth: u8,
    /// Unique in the listing and the same across listings, so what the
    /// user folded stays folded when the list is read again.
    pub key: String,
    pub parent: Option<String>,
    /// The environment it belongs to, for its name and its actions.
    pub env: Option<String>,
    /// The VM it is in, by domain.
    pub vm: Option<String>,
}

/// One container, as [`INSPECT_FORMAT`] has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inspected {
    pub id: String,
    pub name: String,
    pub state: String,
    /// Unix seconds; 0 or less when it never started.
    pub started: i64,
    pub image_name: String,
    pub image_id: String,
    pub volumes: Vec<String>,
    pub labels: BTreeMap<String, String>,
}

impl Inspected {
    fn label(&self, key: &str) -> Option<&str> {
        self.labels
            .get(key)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    }
}

/// Each container `podman inspect` printed under [`INSPECT_FORMAT`]. A line
/// that does not parse is left out rather than failing the rest.
pub fn parse_inspect(stdout: &str) -> Vec<Inspected> {
    stdout
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(8, '\t');
            let id = fields.next()?.trim().to_string();
            let name = fields.next()?.trim_start_matches('/').to_string();
            let state = fields.next()?.to_string();
            let started = fields.next()?.trim().parse().unwrap_or(0);
            let image_name = fields.next()?.to_string();
            let image_id = fields.next()?.to_string();
            let volumes = fields
                .next()?
                .split(',')
                .filter(|v| !v.is_empty())
                .map(str::to_string)
                .collect();
            let labels = serde_json::from_str(fields.next()?).unwrap_or_default();
            (!id.is_empty()).then_some(Inspected {
                id,
                name,
                state,
                started,
                image_name,
                image_id,
                volumes,
                labels,
            })
        })
        .collect()
}

/// One image, as [`IMAGES_FORMAT`] has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageLine {
    /// Podman's short id, a prefix of the full one a container names.
    pub id: String,
    pub name: String,
    pub size: String,
    pub containers: u32,
}

pub fn parse_images(stdout: &str) -> Vec<ImageLine> {
    stdout
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            Some(ImageLine {
                id: fields.next()?.trim().to_string(),
                name: fields.next()?.to_string(),
                size: fields.next()?.to_string(),
                containers: fields.next()?.trim().parse().unwrap_or(0),
            })
        })
        .filter(|image| !image.id.is_empty())
        .collect()
}

/// What one running VM holds, as read.
pub struct VmListing<'a> {
    pub domain: &'a str,
    pub containers: &'a [Inspected],
    pub images: &'a [ImageLine],
    pub volumes: &'a [String],
}

/// The rows under one VM row: see the module's comment for the order.
/// `workspace` is the workspace's key; `envs` every environment's id, for
/// placing a volume no container mounts by its name; `grants` a dev
/// container's grant, said after its uptime.
pub fn vm_tree(
    vm: &VmListing<'_>,
    workspace: &str,
    envs: &[String],
    grants: &BTreeMap<String, String>,
) -> Vec<ResourceRow> {
    let mut rows = Vec::new();
    let vm_key = format!("vm:{}", vm.domain);
    let ours: Vec<&Inspected> = vm
        .containers
        .iter()
        .filter(|c| c.label(LABEL_WORKSPACE) == Some(workspace))
        .collect();
    let mut dev: Vec<&Inspected> = ours
        .iter()
        .copied()
        .filter(|c| c.label(LABEL_ENV).is_some())
        .collect();
    // The primary first, then by environment.
    dev.sort_by_key(|c| {
        (
            c.label(LABEL_ENV) != Some("primary"),
            c.label(LABEL_ENV).map(str::to_string),
        )
    });
    for container in &dev {
        let env = container.label(LABEL_ENV).map(str::to_string);
        let key = container_rows(
            &mut rows,
            vm,
            container,
            Role::Dev,
            1,
            &vm_key,
            env.clone(),
            grants,
        );
        let mut services: Vec<&Inspected> = ours
            .iter()
            .copied()
            .filter(|c| c.label(LABEL_ENV).is_none() && c.label(LABEL_SERVICE_OF) == env.as_deref())
            .collect();
        services.sort_by(|a, b| a.name.cmp(&b.name));
        for service in services {
            let name = service
                .label(LABEL_COMPOSE_SERVICE)
                .unwrap_or(&service.name)
                .to_string();
            container_rows(
                &mut rows,
                vm,
                service,
                Role::Service(name),
                2,
                &key,
                env.clone(),
                grants,
            );
        }
    }
    // Services whose dev container is gone, the keeper, and the rest.
    let placed = |c: &Inspected| {
        c.label(LABEL_ENV).is_some()
            || c.label(LABEL_SERVICE_OF)
                .is_some_and(|of| dev.iter().any(|d| d.label(LABEL_ENV) == Some(of)))
    };
    let mut rest: Vec<&Inspected> = ours.iter().copied().filter(|c| !placed(c)).collect();
    rest.sort_by_key(|c| (c.label(LABEL_KEEPER).is_none(), c.name.clone()));
    for container in rest {
        let (role, env) = if container.label(LABEL_KEEPER).is_some() {
            (Role::Keeper, None)
        } else if let Some(of) = container.label(LABEL_SERVICE_OF) {
            let name = container
                .label(LABEL_COMPOSE_SERVICE)
                .unwrap_or(&container.name)
                .to_string();
            (Role::Service(name), Some(of.to_string()))
        } else {
            (Role::Container, None)
        };
        container_rows(&mut rows, vm, container, role, 1, &vm_key, env, grants);
    }
    // What nothing uses: the workspace's volumes no container mounts, by
    // the environment their name says, and images no container runs.
    let prefix = format!("taste-env-{workspace}-");
    let mounted = |volume: &str| {
        vm.containers
            .iter()
            .any(|c| c.volumes.iter().any(|v| v == volume))
    };
    for volume in vm
        .volumes
        .iter()
        .filter(|v| v.starts_with(&prefix) && !mounted(v))
    {
        let rest = &volume[prefix.len()..];
        let env = envs
            .iter()
            .filter(|e| {
                rest.strip_prefix(e.as_str())
                    .is_some_and(|tail| tail.starts_with('-'))
            })
            .max_by_key(|e| e.len())
            .cloned();
        rows.push(ResourceRow {
            info: ResourceInfo {
                kind: ResourceKind::Volume,
                name: volume.clone(),
                id: volume.clone(),
                status: "present · no container mounts it".into(),
                up_since: None,
            },
            role: Role::Volume,
            depth: 1,
            key: format!("{vm_key}/volume:{volume}"),
            parent: Some(vm_key.clone()),
            env,
            vm: Some(vm.domain.to_string()),
        });
    }
    let unused: Vec<&ImageLine> = vm.images.iter().filter(|i| i.containers == 0).collect();
    if !unused.is_empty() {
        let group = format!("{vm_key}/unused");
        rows.push(ResourceRow {
            info: ResourceInfo {
                kind: ResourceKind::Image,
                name: "Images nothing runs".into(),
                id: group.clone(),
                status: match unused.len() {
                    1 => "1 image".into(),
                    n => format!("{n} images"),
                },
                up_since: None,
            },
            role: Role::Unused,
            depth: 1,
            key: group.clone(),
            parent: Some(vm_key.clone()),
            env: None,
            vm: Some(vm.domain.to_string()),
        });
        for image in unused {
            rows.push(ResourceRow {
                info: ResourceInfo {
                    kind: ResourceKind::Image,
                    name: image.name.clone(),
                    id: image.id.clone(),
                    status: image.size.clone(),
                    up_since: None,
                },
                role: Role::Image,
                depth: 2,
                key: format!("{group}/image:{}", image.id),
                parent: Some(group.clone()),
                env: None,
                vm: Some(vm.domain.to_string()),
            });
        }
    }
    rows
}

/// A container's row and its image's and volumes' under it; its key.
#[allow(clippy::too_many_arguments)]
fn container_rows(
    rows: &mut Vec<ResourceRow>,
    vm: &VmListing<'_>,
    container: &Inspected,
    role: Role,
    depth: u8,
    parent: &str,
    env: Option<String>,
    grants: &BTreeMap<String, String>,
) -> String {
    let key = format!("{parent}/container:{}", container.name);
    let grant = (role == Role::Dev)
        .then(|| env.as_ref().and_then(|e| grants.get(e)))
        .flatten()
        .cloned();
    let up_since = (container.state == "running" && container.started > 0).then(|| UpSince {
        started: container.started,
        tail: grant.clone().unwrap_or_default(),
    });
    rows.push(ResourceRow {
        info: ResourceInfo {
            kind: ResourceKind::Container,
            name: container.name.clone(),
            id: container.id.clone(),
            status: match &grant {
                Some(grant) if up_since.is_none() => format!("{} · {grant}", container.state),
                _ => container.state.clone(),
            },
            up_since,
        },
        role,
        depth,
        key: key.clone(),
        parent: Some(parent.to_string()),
        env: env.clone(),
        vm: Some(vm.domain.to_string()),
    });
    let image = vm
        .images
        .iter()
        .find(|i| !i.id.is_empty() && container.image_id.starts_with(&i.id));
    rows.push(ResourceRow {
        info: ResourceInfo {
            kind: ResourceKind::Image,
            name: image.map_or(container.image_name.clone(), |i| {
                if i.name.starts_with("<none>") {
                    container.image_name.clone()
                } else {
                    i.name.clone()
                }
            }),
            id: container.image_id.clone(),
            status: image.map(|i| i.size.clone()).unwrap_or_default(),
            up_since: None,
        },
        role: Role::Image,
        depth: depth + 1,
        key: format!("{key}/image"),
        parent: Some(key.clone()),
        env: env.clone(),
        vm: Some(vm.domain.to_string()),
    });
    for volume in &container.volumes {
        rows.push(ResourceRow {
            info: ResourceInfo {
                kind: ResourceKind::Volume,
                name: volume.clone(),
                id: volume.clone(),
                status: "present".into(),
                up_since: None,
            },
            role: Role::Volume,
            depth: depth + 1,
            key: format!("{key}/volume:{volume}"),
            parent: Some(key.clone()),
            env: env.clone(),
            vm: Some(vm.domain.to_string()),
        });
    }
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    /// zanjero's VM as `podman inspect` and `podman images` printed it on
    /// 2026-12-06, the keeper's labels cut to the ones that matter.
    const INSPECT: &str = concat!(
        "c1de\ttaste-keeper-w\trunning\t1796603414\tlocalhost/taste-img-0bc5:latest\t948c1ee66934aa\t\t{\"taste.keeper\":\"5\",\"taste.workspace\":\"w\"}\n",
        "ee5d\ttaste-w-primary-gcs\trunning\t1796606615\tdocker.io/fsouza/fake-gcs-server:1.56.1\t9b8977671831aa\t\t{\"com.docker.compose.service\":\"gcs\",\"taste.env-service\":\"primary\",\"taste.workspace\":\"w\"}\n",
        "fafc\ttaste-w-primary-s3\trunning\t1796606614\tdocker.io/rustfs/rustfs:1.0.7\t4e6d414b92e6aa\ttaste-env-w-primary-cfg-s3-data,\t{\"com.docker.compose.service\":\"s3\",\"taste.env-service\":\"primary\",\"taste.workspace\":\"w\"}\n",
        "5cd2\ttaste-w-primary\trunning\t1796606615\tdocker.io/library/taste-img-35f3-dev:latest\t889a76072873aa\ttaste-env-w-primary-cfg-go-mod,taste-env-w-primary-home,\t{\"com.docker.compose.service\":\"dev\",\"taste.env\":\"primary\",\"taste.workspace\":\"w\"}\n",
        "77aa\ttaste-w-e-k7m2qx\texited\t1796600000\tdocker.io/library/taste-img-35f3-dev:latest\t889a76072873aa\ttaste-env-w-e-k7m2qx-home,\t{\"taste.env\":\"e-k7m2qx\",\"taste.workspace\":\"w\"}\n",
        "9999\tsomeone-else\trunning\t1\tx\tffff\t\t{\"taste.workspace\":\"other\"}\n",
    );
    const IMAGES: &str = concat!(
        "889a76072873\tdocker.io/library/taste-img-35f3-dev:latest\t1.24 GB\t2\n",
        "948c1ee66934\t<none>:<none>\t395 MB\t1\n",
        "4e6d414b92e6\tdocker.io/rustfs/rustfs:1.0.7\t360 MB\t1\n",
        "9b8977671831\tdocker.io/fsouza/fake-gcs-server:1.56.1\t58.5 MB\t1\n",
        "7bbeef4f5aa5\tdocker.io/library/golang:1.27.4-trixie\t913 MB\t0\n",
    );

    fn tree() -> Vec<ResourceRow> {
        let containers = parse_inspect(INSPECT);
        let images = parse_images(IMAGES);
        let volumes = [
            "taste-env-w-primary-home",
            "taste-env-w-primary-cfg-go-mod",
            "taste-env-w-primary-cfg-s3-data",
            "taste-env-w-e-k7m2qx-home",
            "taste-env-w-i-0002-cfg-cache",
            "unrelated",
        ]
        .map(String::from);
        let envs = ["primary", "e-k7m2qx", "i-0002"].map(String::from);
        let grants = BTreeMap::from([("primary".to_string(), "4.0 GiB granted".to_string())]);
        vm_tree(
            &VmListing {
                domain: "taste-w-fedtyy",
                containers: &containers,
                images: &images,
                volumes: &volumes,
            },
            "w",
            &envs,
            &grants,
        )
    }

    /// Each environment's dev container with its own beneath it, its
    /// Compose services among them; the keeper; what nothing uses; and
    /// nothing of another workspace's.
    #[test]
    fn a_vm_is_drawn_as_its_workspace_holds_it() {
        let rows = tree();
        let drawn: Vec<(u8, &str)> = rows
            .iter()
            .map(|r| (r.depth, r.info.name.as_str()))
            .collect();
        assert_eq!(
            drawn,
            [
                (1, "taste-w-primary"),
                (2, "docker.io/library/taste-img-35f3-dev:latest"),
                (2, "taste-env-w-primary-cfg-go-mod"),
                (2, "taste-env-w-primary-home"),
                (2, "taste-w-primary-gcs"),
                (3, "docker.io/fsouza/fake-gcs-server:1.56.1"),
                (2, "taste-w-primary-s3"),
                (3, "docker.io/rustfs/rustfs:1.0.7"),
                (3, "taste-env-w-primary-cfg-s3-data"),
                (1, "taste-w-e-k7m2qx"),
                (2, "docker.io/library/taste-img-35f3-dev:latest"),
                (2, "taste-env-w-e-k7m2qx-home"),
                (1, "taste-keeper-w"),
                // An image with no name of its own goes by the one the
                // container asked for.
                (2, "localhost/taste-img-0bc5:latest"),
                (1, "taste-env-w-i-0002-cfg-cache"),
                (1, "Images nothing runs"),
                (2, "docker.io/library/golang:1.27.4-trixie"),
            ]
        );
    }

    #[test]
    fn each_row_knows_its_place_and_its_owner() {
        let rows = tree();
        let find = |name: &str| rows.iter().find(|r| r.info.name == name).unwrap();
        let primary = find("taste-w-primary");
        assert_eq!(primary.role, Role::Dev);
        assert_eq!(primary.env.as_deref(), Some("primary"));
        assert_eq!(
            primary.info.up_since.as_ref().unwrap().tail,
            "4.0 GiB granted"
        );
        let s3 = find("taste-w-primary-s3");
        assert_eq!(s3.role, Role::Service("s3".into()));
        assert_eq!(s3.parent.as_deref(), Some(primary.key.as_str()));
        assert_eq!(s3.env.as_deref(), Some("primary"));
        assert!(s3.info.up_since.as_ref().unwrap().tail.is_empty());
        let stopped = find("taste-w-e-k7m2qx");
        assert!(stopped.info.up_since.is_none());
        assert_eq!(stopped.info.status, "exited");
        assert_eq!(find("taste-keeper-w").role, Role::Keeper);
        // A volume left behind belongs to the environment its name says,
        // the longest id that fits.
        let left = find("taste-env-w-i-0002-cfg-cache");
        assert_eq!(left.env.as_deref(), Some("i-0002"));
        assert_eq!(left.parent.as_deref(), Some("vm:taste-w-fedtyy"));
        let unused = find("Images nothing runs");
        assert_eq!(unused.info.status, "1 image");
        let golang = find("docker.io/library/golang:1.27.4-trixie");
        assert_eq!(golang.info.status, "913 MB");
        assert_eq!(golang.parent.as_deref(), Some(unused.key.as_str()));
        let keys: std::collections::BTreeSet<&str> = rows.iter().map(|r| r.key.as_str()).collect();
        assert_eq!(keys.len(), rows.len(), "every key is unique");
    }
}
