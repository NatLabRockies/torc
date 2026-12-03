# Design & Architecture

Internal design documentation for developers.

- [Client Architecture](./client.md) - Torc client design
- [RDP Bootstrap for Windows Workers](./rdp-windows-workers.md) - Proposed admin-free Windows
  deployment through Windows App
- [Worker Enrollment](./worker-enrollment.md) - Proposed scoped, revocable worker credentials
- [HTTP API Design](./http-api.md) - REST API conventions and design principles
- [Workflow Actions](./workflow-actions.md) - Workflow action system
- [Web Dashboard Design](./dashboard.md) - torc-dash server: CLI delegation, AI chat, security model
- [Dashboard Frontend Design](./dashboard-frontend.md) - Server-rendered UI with Datastar:
  structure, state, conventions
- [Torc Desktop Design](./desktop.md) - Desktop app: SSH tunnel to a UNIX socket, askpass relay,
  session lifecycle
- [Server API Handler](./server.md) - Server implementation
- [Central Database](./database.md) - Database schema and design
- [Workflow Recovery Design](./recovery.md) - Recovery system architecture
- [Failure Handler Design](./failure-handlers.md) - Failure handler implementation
- [AI-Assisted Recovery Design](./ai-assisted-recovery.md) - AI-assisted error classification
- [Workflow Graph](./workflow-graph.md) - Dependency graph implementation
- [Interface Architecture](./interfaces.md) - Interface design patterns
- [RO-Crate Generation Design](./ro-crate.md) - RO-Crate entity lifecycle and provenance flow
- [Slurm Job Step Monitoring](./srun-monitoring.md) - srun wrapping, sstat monitoring, sacct
  collection
