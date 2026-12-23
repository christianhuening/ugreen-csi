# The database of deploy/examples/postgres.yaml, and what a restart of the NAS must not do to it. For the tests
# nix/tests/kubernetes-*.nix, which put it behind kubernetes.py.

from collections.abc import Callable

POSTGRES_POD = "postgres-0"
PASSWORD = "only-for-this-test"

# Inserts one row after the other and notes every row that the database has confirmed. The note is on the disk before
# the next row is inserted.
ROW_WRITER = """
row=1000000
while true; do
  row=$((row + 1))
  if timeout 5 psql --quiet --command="insert into entries values ($row)" 2> /dev/null; then
    echo $row >> "$CONFIRMED" && sync "$CONFIRMED"
  else
    sleep 0.2
  fi
done
"""


# Takes the file that the liveness probe reads out of the node's memory.
FORGET_PROBE_FILE = "dd if=$PGDATA/PG_VERSION iflag=nocache count=0 status=none"


class Database:
    """One database in a namespace of its own, made from the example. Programs on `node1` are its clients.

    `node1` also keeps the record of the confirmed rows. If it crashes, the row that was confirmed last can be missing
    in the record, but no other one. The writer does not start again by itself.
    """

    def __init__(self, namespace: str) -> None:
        self.namespace = namespace
        self.confirmed = f"/var/tmp/confirmed-{namespace}"
        self.environment = ""

    def create(self) -> None:
        """Does what the example's comments say. The password is all that an owner has to fill in."""
        example = node1.succeed("cat /etc/ugreen-csi/postgres.yaml")
        t.assertEqual(example.count('password: ""'), 1)
        kubectl(f"create namespace {self.namespace}")
        apply(
            example.replace('password: ""', f'password: "{PASSWORD}"'), self.namespace
        )

    def wait_until_created(self) -> None:
        kubectl(
            f"--namespace {self.namespace} rollout status statefulset/postgres --timeout=300s",
            timeout=START,
        )
        address = get("service/postgres", self.namespace)["spec"]["clusterIP"]
        self.environment = (
            f"PGHOST={address} PGUSER=postgres PGPASSWORD={PASSWORD} PGCONNECT_TIMEOUT=2"
            f" CONFIRMED={self.confirmed}"
        )
        # A new Service reaches its pod a moment after the pod is ready.
        node1.wait_until_succeeds(
            f"{self.environment} psql --command='select 1'", timeout=SOON
        )
        self.sql("create table entries (id bigint primary key)")
        self.sql("insert into entries select generate_series(1, 1000)")
        node1.succeed(f"seq 1 1000 > {self.confirmed} && sync {self.confirmed}")
        self.identifier = self.system_identifier()
        self.volume = volume_of("postgres", self.namespace)
        # No `sync` here: a NAS that crashes from now on must not take away anything that the database needs.
        self.watch_mount()

    def sql(self, statement: str) -> str:
        # A busy computer can stop the machines for some seconds.
        return node1.succeed(
            f"{self.environment} PGCONNECT_TIMEOUT=30"
            f" psql --tuples-only --no-align --command={shlex.quote(statement)}"
        ).strip()

    def system_identifier(self) -> str:
        """`initdb` gives every new database another one."""
        return self.sql("select system_identifier from pg_control_system()")

    def answers(self) -> bool:
        """A new client that reads the table."""
        status, _ = node1.execute(
            f"{self.environment} timeout 5 psql --command='select count(*) from entries'"
        )
        return status == 0

    def start_writing(self) -> None:
        node1.succeed(
            f'systemd-run --unit=writer-{self.namespace} --setenv=PATH="$PATH"'
            f" {' '.join(f'--setenv={variable}' for variable in self.environment.split())}"
            f" bash -c {shlex.quote(ROW_WRITER)}"
        )
        self.wait_for_more_rows()

    def confirmed_rows(self) -> int:
        return int(node1.succeed(f"wc --lines < {self.confirmed}"))

    def wait_for_more_rows(self, count: int = 20) -> None:
        """Waits until the running writer has had some more rows confirmed."""
        rows = self.confirmed_rows()
        node1.wait_until_succeeds(
            f"[ $(wc --lines < {self.confirmed}) -ge {rows + count} ]", timeout=SOON
        )

    def become_idle(self) -> None:
        """Leaves nothing that the database would still have to write."""
        self.sql("checkpoint")

    def watch_mount(self) -> None:
        """Watches from now on that the pod's directory always has a mount.

        In an empty directory on the node's own disk, a starting container would create a new, empty database.
        """
        directory = pod_directory(POSTGRES_POD, "postgres", self.namespace)
        watch = f"while grep --quiet ' {directory} ' /proc/self/mountinfo; do sleep 0.01; done"
        node1.succeed(
            f'systemd-run --unit=watch-{self.namespace} --setenv=PATH="$PATH"'
            f" bash -c {shlex.quote(watch)}"
        )

    def state(self) -> tuple[str, int, bool]:
        return pod_state(POSTGRES_POD, self.namespace)

    def log(self) -> str:
        """What all of its containers have written."""
        return pod_logs(f"{self.namespace}_{POSTGRES_POD}_*/postgres")

    def check_slow_probe_restarts_nothing(self) -> None:
        """Checks that Kubernetes leaves the database alone while its probe needs longer than a second.

        Here the NAS answers slowly. On a small computer, starting the program can take as long.
        """
        before = self.state(), self.log().count("shutdown request")
        node1.succeed("tc qdisc add dev eth1 root netem delay 1500ms")
        status, milliseconds = in_pod(
            POSTGRES_POD,
            f"{FORGET_PROBE_FILE}; start=$(date +%s%3N); cat $PGDATA/PG_VERSION > /dev/null"
            " && echo $(($(date +%s%3N) - start))",
            self.namespace,
        )
        t.assertEqual(status, 0, milliseconds)
        t.assertGreater(int(milliseconds), 1400)
        # Four probes, and three failures in a row would be enough.
        status, output = in_pod(
            POSTGRES_POD,
            f"for half_second in $(seq 80); do {FORGET_PROBE_FILE}; sleep 0.5; done",
            self.namespace,
        )
        after = self.state(), self.log().count("shutdown request")
        t.assertEqual(after, before)
        t.assertEqual(status, 0, output)
        node1.succeed("tc qdisc delete dev eth1 root")

    def check_nothing_is_lost(self) -> None:
        """Checks that it is the same database in the same directory, with every row that it has confirmed."""
        # In this order, because the writer goes on.
        confirmed = {int(row) for row in node1.succeed(f"cat {self.confirmed}").split()}
        stored = {int(row) for row in self.sql("select id from entries").split()}
        print(
            f"RESULT {self.namespace}: {len(confirmed)} confirmed rows, {len(stored)} stored rows"
        )
        t.assertEqual(confirmed - stored, set())
        t.assertEqual(self.system_identifier(), self.identifier)
        # On a dead disk the image tries to create a new database as well. That must never succeed.
        t.assertEqual(
            self.log().count("Success. You can now start the database server"), 1
        )
        node1.succeed(f"systemctl is-active watch-{self.namespace}")
        # And it takes new rows.
        self.sql(
            "insert into entries values ((select max(id) from entries) + 1000000000)"
        )
        self.sql("delete from entries where id > 1000000000")


class Recovery:
    """Waits until databases have come back by themselves in the same pods after an outage of the NAS."""

    def __init__(self, databases: list[Database]) -> None:
        """Has to be called before the outage."""
        self.before = {database: database.state() for database in databases}

    def wait(self, nas_answered_at: float) -> None:
        """Waits for all databases and reports how long each has taken since the NAS has answered."""
        waiting = set(self.before)
        while waiting:
            for database in sorted(waiting, key=lambda database: database.namespace):
                uid, restarts, is_ready = database.state()
                t.assertEqual(
                    uid, self.before[database][0], "somebody replaced the pod"
                )
                # An idle database that has not noticed anything still answers, from memory.
                if (
                    restarts > self.before[database][1]
                    and is_ready
                    and database.answers()
                ):
                    seconds = time.monotonic() - nas_answered_at
                    print(
                        f"RESULT {database.namespace}: the database answers {seconds:.0f} s after the NAS,"
                        f" container restarts: {restarts - self.before[database][1]}"
                    )
                    waiting.remove(database)
            t.assertLess(time.monotonic() - nas_answered_at, RECOVERY.total_seconds())
            time.sleep(1)


def check_restart(restart: Callable[[], None]) -> tuple[Database, Database]:
    """Restarts the NAS under a database that writes and one that is idle. Both have to come back by themselves.

    Returns them in this order.
    """
    busy, idle = Database("busy"), Database("idle")
    with subtest("two databases run on volumes of the NAS"):
        install()
        for database in [busy, idle]:
            database.create()
        for database in [busy, idle]:
            database.wait_until_created()
        busy.start_writing()

    with subtest("after the restart, both come back by themselves in the same pods"):
        idle.become_idle()
        recovery = Recovery([busy, idle])
        busy.wait_for_more_rows()
        restart()
        recovery.wait(wait_until_nas_answers())

    with subtest(
        "no confirmed row is lost, and no container has ever seen an empty directory"
    ):
        busy.wait_for_more_rows()
        for database in [busy, idle]:
            database.check_nothing_is_lost()
            t.assertEqual(listed_volume(database.volume)["STATE"], "attached to node1")
        check_answers_to_kubelet()
        wait_for_agent()
    return busy, idle


def wait_until_nas_answers() -> float:
    """Returns the time at which the NAS serves its volumes again."""
    node1.wait_until_succeeds(
        f"timeout 1 bash -c '</dev/tcp/{NAS_ADDRESS}/4420'", timeout=START
    )
    return time.monotonic()
