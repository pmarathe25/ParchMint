# Windows project close and memory profile

## Where the close delay came from

A clean project with GitHub disconnected reproduced the pause. Timestamps around
editor projection, workspace persistence, snapshot creation and session close
showed one 1.25-second stall inside session release. The single-writer lease
truncated its ownership token and then requested a synchronous disk flush.
This small write could wait behind unrelated disk activity.

The OS file lock enforces exclusive access. Each acquisition writes a fresh
token, and release clears it under the same lock before unlocking. The token
only coordinates live processes, so acquisition and release can omit the disk
flush. Manuscript saves, recovery journals and History retain their durability
guarantees.

After persistence succeeds, the application dismisses the window before the
renderer tears down. It only requests a fresh project snapshot when a failed
close leaves the editor open. Pending edits still go through the save path.

## How to reproduce the measurements

Use release binaries, separate application-data directories and disposable
copies of the same projects. Open one project per process and allow two seconds
for rendering to settle. Post a normal Windows close request to its top-level
window and measure both time to disappearance and time to process exit. These
measure different parts of shutdown. Alternate the two builds on each drive.

For memory, record Windows private bytes and working set in fresh processes.
Compare renderers on the same small project. For checkpoint validation, use
the same saved project with a 32 MiB research original and start a new process
for each trial. The Git validator still checks object types, paths, project
structure and research contents. It consumes the fetched bytes directly and
omits the separate hash map used to prepare restores.

A disconnected project no longer starts a polling thread. Connecting starts
one worker for that project, and disconnecting signals it to stop.

## Results on the Windows review machine

Each release build ran six times per drive with the default GPU renderer.
The table gives medians for already-saved projects. A close that must save a
draft still depends on the amount of changed data and disk latency.

| Project and storage | Window gone before | Window gone after | Process exited before | Process exited after |
| --- | ---: | ---: | ---: | ---: |
| Sample manuscript on a hard drive | 416 ms | 9 ms | 444 ms | 187 ms |
| Minimal manuscript on an NVMe SSD | 137 ms | 13 ms | 166 ms | 194 ms |

In an earlier six-run series the original hard-drive close reached 1.95 s.
During the paired comparison every updated window disappeared within 26 ms.
The SSD process took longer to exit in this series, even though the window
disappeared earlier. Process-exit measurements include graphics cleanup and
vary with machine load.

The connected-project check used a published manuscript restored from GitHub
into a fresh profile. The native application opened that copy and ran for
12 seconds before each close. Across three closes on the SSD, the window
disappeared in 7–24 ms (median 19 ms).

The small project's idle private memory stayed near 250 MiB with the default
renderer. Forcing the existing `ICED_BACKEND=tiny-skia` software renderer
measured about 20 MiB. Both measurements used the same small project at idle.

With the 32 MiB attachment, three fresh processes per version gave median
validation times of 2.07 s before and 1.21 s after in the unoptimized test
binary. Peak working set moved from 77.1 to 75.4 MiB. Peak sampled private
memory remained near 66 MiB. The Git object still has to be read and its
contents validated.
