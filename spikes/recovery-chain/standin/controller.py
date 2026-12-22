"""CSI controller service of the stand-in. It holds the "NAS" itself instead of calling an agent."""

import functools
import shutil
import threading
import time

import csi_pb2
import csi_pb2_grpc
import grpc

import events
import nas

CAPABILITIES = [
    "CREATE_DELETE_VOLUME",
    "PUBLISH_UNPUBLISH_VOLUME",
    "LIST_VOLUMES",
    "LIST_VOLUMES_PUBLISHED_NODES",
    "SINGLE_NODE_MULTI_WRITER",
]


def nas_call(method):
    """One call at a time; an unreachable NAS becomes UNAVAILABLE."""

    @functools.wraps(method)
    def wrapper(self, request, context):
        with self.lock:
            started = time.monotonic()
            details = {"node": request.node_id} if hasattr(request, "node_id") else {}
            try:
                nas.check_reachable()
                response, outcome = method(self, request)
            except nas.Unreachable as error:
                events.record("controller", method.__name__, outcome=str(error), **details)
                context.abort(grpc.StatusCode.UNAVAILABLE, str(error))
            except Exception as error:
                events.record("controller", method.__name__, outcome=f"ERROR {error}", **details)
                context.abort(grpc.StatusCode.INTERNAL, str(error))
            seconds = round(time.monotonic() - started, 3)
            events.record("controller", method.__name__, outcome=outcome, seconds=seconds, **details)
            if method.__name__ == "ControllerPublishVolume" and nas.take_lost_answer():
                events.record("controller", method.__name__, outcome="ANSWER LOST")
                context.abort(grpc.StatusCode.UNAVAILABLE, "the answer got lost (simulated)")
            return response

    return wrapper


class ControllerService(csi_pb2_grpc.ControllerServicer):
    def __init__(self):
        self.lock = threading.Lock()

    def ControllerGetCapabilities(self, request, context):
        capability = csi_pb2.ControllerServiceCapability
        return csi_pb2.ControllerGetCapabilitiesResponse(
            capabilities=[capability(rpc=capability.RPC(type=getattr(capability.RPC, name))) for name in CAPABILITIES]
        )

    @nas_call
    def CreateVolume(self, request):
        size = request.capacity_range.required_bytes
        volume_id = nas.create_volume(request.name, size)
        volume = csi_pb2.Volume(volume_id=volume_id, capacity_bytes=size)
        return csi_pb2.CreateVolumeResponse(volume=volume), f"volume {volume_id}"

    @nas_call
    def DeleteVolume(self, request):
        shutil.rmtree(nas.VOLUMES_DIRECTORY / request.volume_id, ignore_errors=True)
        return csi_pb2.DeleteVolumeResponse(), "deleted"

    @nas_call
    def ControllerPublishVolume(self, request):
        volume = nas.Volume(request.volume_id)
        publish_context = volume.attach(request.node_id)
        outcome = f"generation {volume.record['generation']}, answer {volume.record['answers']}"
        return csi_pb2.ControllerPublishVolumeResponse(publish_context=publish_context), outcome

    @nas_call
    def ControllerUnpublishVolume(self, request):
        nas.Volume(request.volume_id).detach(request.node_id)
        return csi_pb2.ControllerUnpublishVolumeResponse(), "detached"

    @nas_call
    def ListVolumes(self, request):
        entries = []
        summary = []
        for volume in nas.list_volumes():
            reported_node = volume.reported_node()
            entries.append(
                csi_pb2.ListVolumesResponse.Entry(
                    volume=csi_pb2.Volume(volume_id=volume.volume_id, capacity_bytes=volume.record["size"]),
                    status=csi_pb2.ListVolumesResponse.VolumeStatus(
                        published_node_ids=[reported_node] if reported_node else []
                    ),
                )
            )
            summary.append(f"generation {volume.record['generation']} reported as attached to {reported_node}")
        return csi_pb2.ListVolumesResponse(entries=entries), "; ".join(summary) or "no volumes"

    def ValidateVolumeCapabilities(self, request, context):
        confirmed = csi_pb2.ValidateVolumeCapabilitiesResponse.Confirmed(
            volume_capabilities=request.volume_capabilities
        )
        return csi_pb2.ValidateVolumeCapabilitiesResponse(confirmed=confirmed)
