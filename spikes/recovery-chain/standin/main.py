"""Stand-in for the ugreen-csi driver. Throwaway code for one experiment, see ../RESULT.md.

standin controller   CSI controller service, together with the "NAS" and its records
standin node         CSI node service
standin nas hang     the NAS disappears: every read and write waits, the controller cannot reach the agent
standin nas restart  the NAS is back after a reboot: old disks are dead, no volume is attached any more
"""

import os
import sys
from concurrent import futures

import csi_pb2
import csi_pb2_grpc
import grpc

import nas
from controller import ControllerService
from node import NodeService

DRIVER_NAME = "ugreen-csi.huenix.de"


class IdentityService(csi_pb2_grpc.IdentityServicer):
    def GetPluginInfo(self, request, context):
        return csi_pb2.GetPluginInfoResponse(name=DRIVER_NAME, vendor_version="spike")

    def GetPluginCapabilities(self, request, context):
        service = csi_pb2.PluginCapability.Service(type=csi_pb2.PluginCapability.Service.CONTROLLER_SERVICE)
        return csi_pb2.GetPluginCapabilitiesResponse(capabilities=[csi_pb2.PluginCapability(service=service)])

    def Probe(self, request, context):
        return csi_pb2.ProbeResponse()


def serve(register_service):
    socket_path = os.environ["CSI_SOCKET"]
    if os.path.exists(socket_path):
        os.unlink(socket_path)
    server = grpc.server(futures.ThreadPoolExecutor(max_workers=8))
    csi_pb2_grpc.add_IdentityServicer_to_server(IdentityService(), server)
    register_service(server)
    server.add_insecure_port(f"unix://{socket_path}")
    server.start()
    server.wait_for_termination()


def main():
    match sys.argv[1:]:
        case ["controller"]:
            serve(lambda server: csi_pb2_grpc.add_ControllerServicer_to_server(ControllerService(), server))
        case ["node"]:
            node_service = NodeService(os.environ["NODE_NAME"])
            serve(lambda server: csi_pb2_grpc.add_NodeServicer_to_server(node_service, server))
        case ["nas", "hang"]:
            nas.hang()
        case ["nas", "restart"]:
            nas.restart()
        case _:
            sys.exit(__doc__)


main()
