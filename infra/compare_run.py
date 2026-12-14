"""Small, single-command wait4 parent for compare_tools.measure. Run with python -IS."""

import os
import signal
import sys
import time


def run(timeout, output, args):
    timed_out = False

    def expired(signum, frame):
        nonlocal timed_out
        timed_out = True
        os.killpg(pid, signal.SIGKILL)

    signal.signal(signal.SIGALRM, expired)
    actions = [(os.POSIX_SPAWN_DUP2, output, 1), (os.POSIX_SPAWN_CLOSE, output)]
    start = time.monotonic_ns()
    pid = os.posix_spawn(args[0], args, os.environ, file_actions=actions, setpgroup=0)
    signal.alarm(timeout)
    _, status, usage = os.wait4(pid, 0)
    elapsed = time.monotonic_ns() - start
    signal.alarm(0)
    if status:
        reason = " (timed out)" if timed_out else ""
        sys.exit(f"{args[0]} {args[1]} exited {os.waitstatus_to_exitcode(status)}{reason}")
    print(elapsed / 1e6, (usage.ru_utime + usage.ru_stime) * 1000, usage.ru_maxrss)


if __name__ == "__main__":
    # Linux charges pre-exec RSS to the child. Fork the small interpreter once
    # to leave its file-backed pages and the driver's JSON buffers out of the peak.
    child = os.fork()
    if child:
        sys.exit(os.waitstatus_to_exitcode(os.waitpid(child, 0)[1]))
    run(int(sys.argv[1]), int(sys.argv[2]), sys.argv[3:])
