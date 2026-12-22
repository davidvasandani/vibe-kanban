# Internal states

A live launch blocks unowned stop. On cancellation, a worker launch becomes LaunchInterrupted and a local spawn remains uncertain. Only a successful guarded transition from running to the requested terminal status clears the interrupted worker marker. A PGID or any worker job vetoes the write. The existing queued restart identity is the session and queued timestamp. One removal transfers ownership.
