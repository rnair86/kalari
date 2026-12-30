"""Stdio tee: log JSON-RPC frames between a client and `kalari serve`.

Usage: tee.py <logfile> <command> [args...]
"""

import os
import subprocess
import sys
import threading

log_path, command = sys.argv[1], sys.argv[2:]
log = open(log_path, "ab", buffering=0)
lock = threading.Lock()


def record(prefix, line):
    with lock:
        log.write(prefix + line.rstrip(b"\r\n") + b"\n")


record(b"# cwd ", os.getcwd().encode())
child = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE)


def pump(source, sink, prefix):
    for line in iter(source.readline, b""):
        record(prefix, line)
        sink.write(line)
        sink.flush()


def client_to_server():
    pump(sys.stdin.buffer, child.stdin, b"C> ")
    child.stdin.close()


threading.Thread(target=client_to_server, daemon=True).start()
pump(child.stdout, sys.stdout.buffer, b"S> ")
sys.exit(child.wait())
