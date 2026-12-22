# Runs inside the NixOS test driver, which provides machine, subtest and start_all.
import datetime
import json
import re
import time

SCENARIO = "@scenario@"
PSQL = "psql --host=10.43.0.100 --username=postgres --no-psqlrc --tuples-only --no-align"
POD_LOGS = "/var/lib/pod-logs/default_postgres-0_*/postgres/*.log"
INITDB_STARTED = "The files belonging to this database system will be owned by user"
INTERESTING_LOG_LINES = re.compile(
    "CONTAINER-START|PANIC|initdb|Input/output error|aborting startup|shut down|shutdown|interrupted"
    "|ready to accept connections|No such file"
)


def now():
    return float(machine.succeed("date +%s.%N"))


def sql(statement):
    return machine.succeed(f'{PSQL} --command="{statement}"').strip()


def database_answers():
    """A new connection that has to read the table. PostgreSQL answers simpler questions even without its disk."""
    return machine.execute(f"timeout 5 {PSQL} --command='select count(*) from entries'")[0] == 0


def events_since(start):
    lines = machine.succeed("cat /var/lib/standin/events.log").splitlines()
    return [event for event in map(json.loads, lines) if event["time"] >= start]


def container_log_since(start):
    """Lines of all PostgreSQL containers there ever were, as (time, text), in order."""
    found = []
    for line in machine.succeed(f"cat {POD_LOGS}").splitlines():
        timestamp, _stream, _tag, text = line.split(" ", 3)
        seconds = datetime.datetime.fromisoformat(re.sub(r"(\.\d{6})\d*Z", r"\1+00:00", timestamp)).timestamp()
        if seconds >= start:
            found.append((seconds, text))
    return sorted(found)


def pod_state():
    status, output = machine.execute("kubectl get pod postgres-0 --output json 2>/dev/null")
    if status != 0:
        return None
    pod = json.loads(output)
    container = (pod["status"].get("containerStatuses") or [{"restartCount": 0, "ready": False}])[0]
    return {"uid": pod["metadata"]["uid"], "restarts": container["restartCount"], "ready": container["ready"]}


def volume_attachment():
    return machine.succeed("kubectl get volumeattachments --output jsonpath='{.items[*].metadata.uid}'")


def start_cluster():
    start_all()
    machine.wait_for_unit("k3s")
    machine.wait_until_succeeds("kubectl get serviceaccount default")
    machine.succeed("kubectl apply -f @manifests@/driver.yaml")
    machine.succeed("kubectl --namespace kube-system rollout status deployment/standin-controller --timeout=300s")
    machine.succeed("kubectl --namespace kube-system rollout status daemonset/standin-node --timeout=300s")
    machine.succeed("kubectl apply -f @manifests@/postgres.yaml")
    machine.wait_until_succeeds(f"{PSQL} --command='select 1'", timeout=300)
    sql("create table entries (id bigint primary key, note text)")
    sql("insert into entries select number, 'written before the test' from generate_series(1, 1000) number")
    # The first attachment is only reported as attached after three answers. Wait, so that this is over.
    machine.wait_until_succeeds("grep -q 'reported as attached to machine' /var/lib/standin/events.log", timeout=300)


def start_writing():
    machine.succeed("systemd-run --unit=writer @writer@")
    machine.wait_until_succeeds("test $(wc -l < /var/lib/writer-confirmed) -gt 50", timeout=60)


def become_idle():
    sql("checkpoint")
    time.sleep(20)


def nas_restart():
    machine.succeed("standin nas restart")
    return now()


def describe(event):
    details = " ".join(f"{key}={event[key]}" for key in ("generation", "seconds") if event.get(key) is not None)
    return (
        f"{event['component']}: {event['event']}: {event['outcome']} {details}"
        if "outcome" in event
        else event["event"]
    )


def print_timeline(title, began, back):
    entries = [(event["time"], describe(event)) for event in events_since(began - 5)]
    entries += [
        (seconds, f"postgres: {text}")
        for seconds, text in container_log_since(began - 5)
        if INTERESTING_LOG_LINES.search(text)
    ]
    print(f"=== TIMELINE {title} (seconds since the NAS was back)")
    for seconds, text in sorted(entries):
        print(f"TIMELINE {seconds - back:+8.1f} {text}")


def check_no_empty_directory():
    starts = [text for _, text in container_log_since(0) if "CONTAINER-START" in text]
    print("\n".join(starts))
    assert "listing=[lost+found ]" in starts[0], "the first container finds a new volume"
    for start in starts:
        assert re.search(r"mount=\[\d+:\d+ /\]", start), f"not a volume of its own: {start}"
    for start in starts[1:]:
        assert "listing=[18 lost+found ]" in start or "Input/output error" in start, f"empty directory: {start}"
    creations = [text for _, text in container_log_since(0) if INITDB_STARTED in text]
    assert len(creations) == 1, f"initdb ran {len(creations)} times"


def check_rows(began, answered):
    if machine.execute("systemctl is-active --quiet writer")[0] == 0:
        confirmed_again = f"tail -n 1 /var/lib/writer-confirmed | awk '{{ exit !($1 > {answered}) }}'"
        machine.wait_until_succeeds(confirmed_again, timeout=60)
    confirmed = set(range(1, 1001))
    previous = None
    longest_pause = 0
    for line in machine.succeed("cat /var/lib/writer-confirmed 2>/dev/null || true").splitlines():
        seconds, row = float(line.split()[0]), int(line.split()[1])
        confirmed.add(row)
        if previous and previous >= began - 5:
            longest_pause = max(longest_pause, seconds - previous)
        previous = seconds
    if longest_pause:
        print(f"RESULT the writing client had to wait {longest_pause:.0f} s")
    stored = {int(row) for row in sql("select id from entries").splitlines()}
    print(f"{len(confirmed)} confirmed rows, {len(stored)} stored rows")
    assert confirmed <= stored, f"lost rows: {sorted(confirmed - stored)[:20]}"


def wait_for_answer(before, back, deleted, timeout):
    """Wait until a new container answers, and return the time."""
    while True:
        state = pod_state()
        if state and (state["uid"] != before["uid"] or state["restarts"] > before["restarts"]) and state["ready"]:
            if database_answers():
                break
        assert now() - back < timeout, "the database does not answer"
        time.sleep(1)
    answered = now()
    print(f"RESULT the database answers {answered - back:.0f} s after the NAS was back")
    if not deleted:
        assert state["uid"] == before["uid"], "somebody replaced the pod"
        print(f"RESULT same pod, {state['restarts'] - before['restarts']} container restarts")
    return answered


def recovery(title, outage, delete_pod=False, timeout=900):
    """One outage, then everything the design promises. outage() returns the time at which the NAS was back."""
    with subtest(title):
        before = pod_state()
        identifier = sql("select system_identifier from pg_control_system()")
        began = now()
        back = None
        try:
            back = outage()
            if delete_pod:
                machine.succeed("kubectl delete pod postgres-0 --wait=false")
            answered = wait_for_answer(before, back, delete_pod, timeout)
            check_rows(began, answered)
            check_no_empty_directory()
            assert sql("select system_identifier from pg_control_system()") == identifier, "another database"
            sql("insert into entries values ((select max(id) from entries) + 1000000000, 'after the recovery')")
            sql("delete from entries where note = 'after the recovery'")
        finally:
            # A little longer, to see that the repaired volume stays untouched.
            time.sleep(100)
            print_timeline(title, began, back or now())
            print(machine.succeed("grep -E 'standin|kubelet/pods/.*csi' /proc/self/mountinfo || true"))


def collect_logs():
    machine.execute("journalctl --unit k3s --output short-precise > /var/lib/pod-logs/k3s.log")
    machine.execute("cp /var/lib/standin/events.log /var/lib/writer-confirmed /var/lib/pod-logs/")
    machine.execute("kubectl get events -A --output yaml > /var/lib/pod-logs/kubernetes-events.yaml")
    machine.execute("kubectl get volumeattachments,pods -A --output yaml > /var/lib/pod-logs/objects.yaml")
    machine.succeed("tar --create --gzip --file /tmp/logs.tar.gz --directory /var/lib/pod-logs .")
    machine.copy_from_vm("/tmp/logs.tar.gz")


def hang_for(seconds, forget_cached_files):
    def outage():
        machine.succeed("standin nas hang")
        if forget_cached_files:
            machine.succeed("echo 1 > /proc/sys/vm/drop_caches")
        time.sleep(seconds)
        print(f"RESULT pod at the end of the outage: {pod_state()}")
        return nas_restart()

    return outage


def busy():
    start_writing()
    recovery("busy database, nobody touches the pod", nas_restart)
    recovery("busy database, the pod is deleted by hand", nas_restart, delete_pod=True)


def idle():
    become_idle()
    recovery("idle database, nobody touches the pod", nas_restart)
    become_idle()
    recovery("idle database, the pod is deleted by hand", nas_restart, delete_pod=True)


def hang():
    start_writing()
    recovery("I/O hangs for 150 s, then fails", hang_for(150, forget_cached_files=False))


def long_hang():
    """Ten minutes, and the file that the liveness probe reads is not in memory: kubelet wants to kill the container."""
    start_writing()
    recovery("I/O and the liveness probe hang for 600 s", hang_for(600, forget_cached_files=True))


def lost_answers():
    start_writing()

    def outage():
        machine.succeed("echo 2 > /var/lib/standin/answers-to-lose")
        return nas_restart()

    recovery("the first two answers get lost", outage)


def lost_answer_without_rule():
    """The counter-check: is the rule 'not attached until answered three times' really needed? And what helps then?"""
    start_writing()
    machine.succeed("echo 1 > /var/lib/standin/answers-required")
    machine.succeed("echo 1 > /var/lib/standin/answers-to-lose")
    before = pod_state()
    began = now()
    back = nas_restart()
    with subtest("without the rule, one lost answer leaves the volume dead"):
        time.sleep(420)
        print_timeline("without the rule", began, back)
        publish_calls = [event for event in events_since(back) if event["event"] == "ControllerPublishVolume"]
        assert [event["outcome"] for event in publish_calls][1:] == ["ANSWER LOST"], publish_calls
        assert not database_answers()
    with subtest("deleting the pod by hand helps only if Kubernetes detaches the volume before the new pod needs it"):
        attachment = volume_attachment()
        deleted = now()
        machine.succeed("kubectl delete pod postgres-0 --wait=false")
        time.sleep(240)
        print_timeline("without the rule, pod deleted by hand", deleted, deleted)
        assert pod_state()["uid"] != before["uid"]
        detached = volume_attachment() != attachment
        print(f"RESULT deleting the pod by hand: detached in time: {detached}, database answers: {database_answers()}")
        assert database_answers() == detached
    with subtest("scaling to zero and back helps"):
        before = pod_state()
        scaled = now()
        machine.succeed("kubectl scale statefulset postgres --replicas=0")
        machine.wait_until_succeeds('test -z "$(kubectl get volumeattachments --output name)"', timeout=300)
        machine.succeed("kubectl scale statefulset postgres --replicas=1")
        answered = wait_for_answer(before, scaled, deleted=True, timeout=420)
        print_timeline("without the rule, scaled to zero and back", scaled, scaled)
        check_rows(began, answered)
        check_no_empty_directory()


def kubelet_restart():
    become_idle()

    def restart_kubelet():
        machine.succeed("systemctl restart k3s")
        machine.wait_until_succeeds("kubectl get --raw /readyz", timeout=120)

    def during_the_outage():
        machine.succeed("standin nas hang")
        time.sleep(20)
        restart_kubelet()
        time.sleep(60)
        return nas_restart()

    def after_the_outage():
        back = nas_restart()
        restart_kubelet()
        return back

    recovery("kubelet restarts while the NAS is away", during_the_outage)
    become_idle()
    recovery("kubelet restarts when the NAS is back, before the repair", after_the_outage)


start_cluster()
try:
    globals()[SCENARIO.replace("-", "_")]()
finally:
    collect_logs()
