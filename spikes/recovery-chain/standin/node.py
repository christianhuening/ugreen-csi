"""CSI node service of the stand-in. Follows the design's check table and its rules for mounts."""

import errno
import functools
import os
import subprocess
import threading
import time

import csi_pb2
import csi_pb2_grpc
import grpc

import disks
import events
import mounts

CAPABILITIES = ["STAGE_UNSTAGE_VOLUME", "SINGLE_NODE_MULTI_WRITER", "GET_VOLUME_STATS"]


def node_call(method):
    """One call at a time. Every error is UNAVAILABLE, which kubelet treats as "maybe done, ask again"."""

    @functools.wraps(method)
    def wrapper(self, request, context):
        with self.lock:
            started = time.monotonic()
            details = {}
            if hasattr(request, "publish_context"):
                details["generation"] = request.publish_context.get("generation")
            try:
                response, outcome = method(self, request)
            except Exception as error:
                seconds = round(time.monotonic() - started, 3)
                events.record("node", method.__name__, outcome=f"ERROR {error}", seconds=seconds, **details)
                context.abort(grpc.StatusCode.UNAVAILABLE, str(error))
            seconds = round(time.monotonic() - started, 3)
            events.record("node", method.__name__, outcome=outcome, seconds=seconds, **details)
            return response

    return wrapper


def visible_disk(mount_point):
    """The disk whose file system is visible at mount_point, or None if nothing is mounted there."""
    layer = mounts.top_layer(mount_point)
    if layer is None:
        return None
    disk = disks.find_by_device_number(layer.device_number)
    if disk is None:
        raise RuntimeError(f"{mount_point} shows device {layer.device_number}, which is not one of our disks")
    return disk


def connect_and_mount(volume_id, publish_context, staging_path):
    generation = int(publish_context["generation"])
    for disk in disks.list_disks():
        if disk.volume == volume_id and disk.generation < generation and not disk.is_dead():
            disks.remove_by_surprise(disk)
    new_disk = disks.find(publish_context["disk"])
    if new_disk is None or new_disk.is_dead():
        raise RuntimeError(f"no living disk {publish_context['disk']}")
    check = subprocess.run(["e2fsck", "-p", new_disk.device_path], capture_output=True, text=True)
    if check.returncode not in (0, 1):
        raise RuntimeError(f"e2fsck found errors, exit code {check.returncode}: {check.stdout}{check.stderr}")
    os.makedirs(staging_path, exist_ok=True)
    disks.run("mount", "-t", "ext4", "-o", "nodiscard", new_disk.device_path, staging_path)


def ensure_staged(volume_id, publish_context, staging_path):
    """The design's check table. Afterwards the staging path shows the living disk of the call's generation."""
    wanted_generation = int(publish_context["generation"])
    present = visible_disk(staging_path)
    if present is None:
        connect_and_mount(volume_id, publish_context, staging_path)
        return "staging: mounted"
    if present.generation > wanted_generation:
        raise RuntimeError(f"late call: generation {present.generation} is already mounted")
    if present.generation < wanted_generation:
        connect_and_mount(volume_id, publish_context, staging_path)
        return f"staging: REPAIRED, generation {present.generation} replaced"
    if present.is_dead():
        raise RuntimeError("the disk is dead and there is no newer attachment yet")
    return "staging: healthy"


class NodeService(csi_pb2_grpc.NodeServicer):
    def __init__(self, node_name):
        self.node_name = node_name
        self.lock = threading.Lock()

    def NodeGetInfo(self, request, context):
        return csi_pb2.NodeGetInfoResponse(node_id=self.node_name)

    def NodeGetCapabilities(self, request, context):
        capability = csi_pb2.NodeServiceCapability
        return csi_pb2.NodeGetCapabilitiesResponse(
            capabilities=[capability(rpc=capability.RPC(type=getattr(capability.RPC, name))) for name in CAPABILITIES]
        )

    @node_call
    def NodeStageVolume(self, request):
        outcome = ensure_staged(request.volume_id, request.publish_context, request.staging_target_path)
        return csi_pb2.NodeStageVolumeResponse(), outcome

    @node_call
    def NodePublishVolume(self, request):
        staging_outcome = ensure_staged(request.volume_id, request.publish_context, request.staging_target_path)
        staged = visible_disk(request.staging_target_path)
        os.makedirs(request.target_path, exist_ok=True)
        published = visible_disk(request.target_path)
        if published == staged:
            return csi_pb2.NodePublishVolumeResponse(), f"{staging_outcome}; pod: healthy"
        mounts.place_private_clone(request.staging_target_path, request.target_path)
        if visible_disk(request.target_path) != staged:
            raise RuntimeError("the pod's directory does not show the staged disk")
        pod_outcome = "mounted" if published is None else f"REPAIRED, generation {published.generation} covered"
        return csi_pb2.NodePublishVolumeResponse(), f"{staging_outcome}; pod: {pod_outcome}"

    @node_call
    def NodeUnpublishVolume(self, request):
        removed_layers = mounts.unmount_until_nothing_is_left(request.target_path)
        if os.path.isdir(request.target_path):
            os.rmdir(request.target_path)
        return csi_pb2.NodeUnpublishVolumeResponse(), f"{removed_layers} layers unmounted"

    @node_call
    def NodeUnstageVolume(self, request):
        staged = visible_disk(request.staging_target_path)
        if staged is not None and not staged.is_dead():
            disks.run("sync", "--file-system", request.staging_target_path)
        removed_layers = mounts.unmount_until_nothing_is_left(request.staging_target_path)
        for disk in disks.list_disks():
            if disk.volume == request.volume_id and not disk.is_dead():
                check_not_in_use(disk)
        return csi_pb2.NodeUnstageVolumeResponse(), f"{removed_layers} layers unmounted"

    @node_call
    def NodeGetVolumeStats(self, request):
        file_system = os.statvfs(request.volume_path)
        usage = csi_pb2.VolumeUsage(
            unit=csi_pb2.VolumeUsage.BYTES,
            total=file_system.f_blocks * file_system.f_frsize,
            available=file_system.f_bavail * file_system.f_frsize,
            used=(file_system.f_blocks - file_system.f_bfree) * file_system.f_frsize,
        )
        return csi_pb2.NodeGetVolumeStatsResponse(usage=[usage]), "ok"


def check_not_in_use(disk):
    try:
        os.close(os.open(disk.device_path, os.O_RDONLY | os.O_EXCL))
    except OSError as error:
        if error.errno == errno.EBUSY:
            raise RuntimeError(f"{disk.name} is still mounted somewhere") from error
        raise
