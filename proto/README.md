# Interfaces

- `agent.proto`: between the controller and the agent on the NAS. Our own.
- `csi.proto`: the Container Storage Interface v1.13.0, unchanged. Copied from
  <https://github.com/container-storage-interface/spec/blob/v1.13.0/csi.proto>
  (commit `b516e92e3d6c0d27e6c8ffd0a956e3918b50f619`), licensed under the
  [Apache License 2.0](https://github.com/container-storage-interface/spec/blob/v1.13.0/LICENSE), the same
  license as this project. SHA-256 of the file:
  `8c5604cb76fefff19c01cf88ebd229e4f8c88c419898b07e4914318d25d84af3`
