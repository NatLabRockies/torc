# Julia client (removed)

The generated Julia API client (`Torc/src/api/`), its package metadata, and its tests were last
shipped in v1.2.1 and have since been removed because the client had no known users.

`Torc/src/Torc.jl` and `Torc/src/map_function.jl` are the hand-written helpers that sat on top of
the generated client. They are kept for reference only and will not load without it. To restore the
client, please [open an issue](https://github.com/NatLabRockies/torc/issues).
