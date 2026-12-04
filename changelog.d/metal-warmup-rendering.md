---
section: performance
---
- macOS windows can draw with wgpu while their direct Metal pipelines finish warming up. An eligible frame switches to the direct renderer once the pipelines are ready.
