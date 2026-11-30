"""Stop the daemon and immediately race two clients to start its successor."""
from concurrent.futures import ThreadPoolExecutor
import json
import os
import subprocess
import tempfile

from probe import AXIOPERA


def main():
    with tempfile.TemporaryDirectory(prefix="axiopera-restart-") as root:
        env = {**os.environ, "AXIOPERA_HOME": root}

        def cli(*args):
            return subprocess.check_output(
                [AXIOPERA, "--caller", "manual:restart", "--json", "daemon", *args],
                env=env, cwd=root, text=True, encoding="utf-8", timeout=30)

        def status():
            return json.loads(cli("status"))["data"]["pid"]

        try:
            previous = status()
            with ThreadPoolExecutor(max_workers=2) as pool:
                for _ in range(5):
                    cli("stop")
                    first, second = [pool.submit(status) for _ in range(2)]
                    current = first.result()
                    assert current == second.result() and current != previous
                    previous = current
        finally:
            cli("stop", "--force")
        print("Five immediate concurrent restarts passed.")


if __name__ == "__main__":
    main()
