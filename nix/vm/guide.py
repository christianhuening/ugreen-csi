# Runs the commands of docs/installation.md exactly as they are printed there, for the tests
# nix/tests/installation-guide*.nix, which put it behind kubernetes.py and postgres.py. It needs the machines of guide.nix.

from dataclasses import dataclass, replace

# Everything that is replaced in the guide, with the reason. The addresses are those of the machines, and guide.nix
# builds the version that the guide names.
REPLACED = {
    # A hostname of the test driver has no hyphen.
    "node-1": "node1",
    # The guide's cluster has four nodes, and the one of the test has two.
    "node-3": "node2",
}

# Where the commands run: as which user, and in which shell. macOS has zsh, and most Linux systems have bash.
PLACES = {
    "nas": ("admin", "bash"),
    "node": ("admin", "bash"),
    "workstation": ("owner", "zsh"),
}

# On the owner's computer, the commands find only the programs that the guide names, and these, which every macOS and
# every usual Linux has.
USUAL_PROGRAMS = ["cat", "diff", "grep", "rm", "sed"]
PROGRAMS = "/run/owner-programs"

# These blocks are for special cases, or another way for others. `installation-guide-other-ways` runs them, and
# `installation-guide` runs all others.
OTHER_WAYS = [
    "move-again",
    "move-one-dump",
    "move-one-user",
    "move-one-restore",
    "move-one-again",
]

# While `agent-status`, the block after the start of the agent, says this, the guide wants the reader to try it again for
# so long. For every other block it is an error.
NOT_STARTED = "cannot reach the agent"
AGENT_START = timedelta(seconds=30)


@dataclass(frozen=True)
class Block:
    """Commands of the guide."""

    name: str
    place: str
    commands: str
    # What the guide says between this block and the next one.
    explanation: str
    # An example of the output, if the guide shows one.
    example: str


def replace_names(text: str) -> str:
    for printed, real in REPLACED.items():
        text = text.replace(printed, real)
    return text


def read_blocks(document: str) -> list[Block]:
    """All commands of the guide. Fails if a block has no mark, or if a mark has no block."""
    parts = document.split("```")
    blocks = []
    for number in range(1, len(parts), 2):
        language, _, commands = parts[number].partition("\n")
        # The output of a command, or the content of a file.
        if language in ["text", "yaml"]:
            continue
        t.assertEqual(language, "", "docs/development.md says how a block is marked")
        mark = parts[number - 1].removesuffix("\n").rpartition("\n")[2]
        found = re.fullmatch(r"<!-- test: ([a-z-]+) on ([a-z]+) -->", mark)
        if found is None:
            t.assertRegex(mark, r"^<!-- not tested: \S.* -->$", f"above {commands}")
            continue
        explanation = parts[number + 1]
        next_block = "".join(parts[number + 2 : number + 3])
        is_example = next_block.startswith("text\n") and "\n#" not in explanation
        blocks.append(
            Block(
                name=found[1],
                place=found[2],
                commands=replace_names(commands),
                explanation=replace_names(explanation),
                example=replace_names(next_block.removeprefix("text\n"))
                if is_example
                else "",
            )
        )
    t.assertEqual(len(blocks), len({block.name for block in blocks}))
    t.assertEqual(len(blocks), document.count("<!-- test:"))
    t.assertLessEqual({block.place for block in blocks}, set(PLACES))
    return blocks


def without_numbers(text: str) -> list[str]:
    """The lines without what differs from one installation to the next: IDs, numbers and the width of columns."""
    text = re.sub(r"[0-9a-f]{8}-[0-9a-f-]{27}", "ID", text)
    text = re.sub(r"[0-9]+(\.[0-9]+)?", "N", text)
    return [re.sub(" +", " ", line) for line in text.strip().splitlines()]


def run_block(
    block: Block,
    machine: BaseMachine,
    answers: tuple[str, ...] = (),
    patience: timedelta = START,
) -> tuple[int, str]:
    """Runs the commands of a block, and returns the exit code and what a person sees.

    The first command that fails ends it, although a shell in a terminal would go on. When the patience is over, Ctrl+C
    ends it.
    """
    user, shell = PLACES[block.place]
    commands = block.commands
    if block.place == "workstation":
        commands = f"PATH={PROGRAMS}\n{commands}"
    machine.succeed(
        f"printf %s {shlex.quote(commands)} > /run/block && chmod a+r /run/block"
    )
    # The shell reads the commands one after the other, as if somebody had pasted them.
    command = (
        f"timeout --signal=INT {patience.total_seconds()}"
        f" {shell} -e -o pipefail -s < /run/block 2>&1"
    )
    if answers:
        command = f"expect /etc/ugreen-csi/answer-questions /run/block {shlex.join(answers)} 2>&1"
    status, output = machine.execute(
        f"su --login {user} --command {shlex.quote(command)}", timeout=START + SOON
    )
    print(f"=== {block.name} on {machine.name}: exit code {status}\n{output}")
    return status, output


def check_expectation(block: Block, output: str, unusual: tuple[str, ...]) -> None:
    """Compares the output with what the guide puts into `backticks` after "You should see"."""
    for paragraph in block.explanation.split("\n\n"):
        for sentence in re.findall(
            r"You should see ((?:[^`.]|`[^`]*`)+)", " ".join(paragraph.split())
        ):
            for expected in re.findall("`([^`]+)`", sentence):
                is_expected = expected not in unusual and not sentence.startswith("no ")
                pattern = re.escape(expected).replace("…", r"\S+")
                t.assertEqual(
                    re.search(pattern, output) is not None,
                    is_expected,
                    f"{block.name}: {expected}",
                )


class Guide:
    """Follows the guide from its beginning to its end."""

    def __init__(self, document: str, left_out: list[str]) -> None:
        """Takes the names of the blocks that this test does not run."""
        self.document = document
        self.blocks = {block.name: block for block in read_blocks(document)}
        t.assertLessEqual(set(left_out), set(self.blocks))
        self.waiting = [name for name in self.blocks if name not in left_out]

    def provide_programs(self) -> None:
        """Gives the commands on the owner's computer the programs that the guide names, and the usual ones."""
        text = " ".join(self.document.split())
        [named] = re.findall(
            r"\*\*on your computer\*\*, which needs the programs ([^.]+)\.", text
        )
        node1.succeed(f"mkdir {PROGRAMS}")
        for name in USUAL_PROGRAMS + re.findall("`([^`]+)`", named):
            node1.succeed(
                f"program=$(command -v {name}) && ln --symbolic $program {PROGRAMS}/"
            )

    def follow(
        self,
        name: str,
        answers: tuple[str, ...] = (),
        unusual: tuple[str, ...] = (),
    ) -> list[str]:
        """Runs the next block of the guide, which has to be this one, and returns what each machine has printed.

        `unusual` are examples of the guide's text that do not fit what the test has prepared.
        """
        self.expect_next(name)
        return self.run(name, answers, unusual)

    def follow_to_error(self, name: str, patience: timedelta = START) -> str:
        """Runs the next block of the guide, which has to be this one and to fail, and returns what the owner sees."""
        self.expect_next(name)
        return self.run_to_error(name, patience)

    def expect_next(self, name: str) -> None:
        t.assertEqual(self.waiting.pop(0), name, "the guide has another order")

    def run_to_error(self, name: str, patience: timedelta = START) -> str:
        """Runs a block for the owner's computer that has to fail."""
        block = self.blocks[name]
        t.assertEqual(block.place, "workstation")
        status, output = run_block(block, node1, patience=patience)
        t.assertNotEqual(status, 0, output)
        return output

    def run(
        self,
        name: str,
        answers: tuple[str, ...] = (),
        unusual: tuple[str, ...] = (),
    ) -> list[str]:
        """Runs a block of the guide once more, or in another place of the test."""
        block = self.blocks[name]
        outputs = []
        machines_of_place = {
            "nas": [nas],
            "node": cluster_nodes(),
            "workstation": [node1],
        }
        for machine in machines_of_place[block.place]:
            start = time.monotonic()
            status, output = run_block(block, machine, answers)
            while (
                name == "agent-status"
                and NOT_STARTED in output
                and time.monotonic() - start < AGENT_START.total_seconds()
            ):
                time.sleep(1)
                status, output = run_block(block, machine, answers)
            t.assertEqual(status, 0, f"{name}: {output}")
            check_expectation(block, output, unusual)
            outputs.append(output)
        return outputs

    def block_for(self, name: str, program: str) -> Block:
        """A block of the guide for the user and the database of another program than `shop`."""
        block = self.blocks[name]
        return replace(block, commands=block.commands.replace("shop", program))

    def log_in(self, user: str, password: str) -> tuple[int, str]:
        """Runs the guide's login for the user and the database of another program, as it says."""
        return run_block(self.block_for("move-login", user), node1, (password,))

    def finish(self) -> None:
        t.assertEqual(self.waiting, [], "the guide has more blocks")

    def file_after(self, sentence: str) -> str:
        """The content of a file that the guide shows after a sentence."""
        t.assertEqual(self.document.count(sentence), 1)
        _, _, rest = self.document.partition(sentence)
        between, _, content = rest.partition("```yaml\n")
        t.assertNotIn("```", between)
        return replace_names(content.partition("```")[0])


def columns(table: str) -> list[dict[str, str]]:
    """The rows of a table of `kubectl`, by the titles of the columns."""
    title, *rows = table.strip().splitlines()
    names = re.split("  +", title.strip())
    return [dict(zip(names, re.split("  +", row.strip()))) for row in rows]


def prepare_downloads() -> None:
    """Stands for the download of the images that do not come from this project.

    Every machine has them already. But only an image from a registry has a digest, and the chart names one.
    """
    values = node1.succeed("cat /etc/ugreen-csi/chart/values.yaml")
    images = re.findall(r"(registry\.k8s\.io/\S+):(\S+)@(sha256:[0-9a-f]+)", values)
    t.assertEqual(len(images), 5)
    for node in cluster_nodes():
        for name, tag, digest in images:
            node.succeed(f"k3s ctr images tag {name}:{tag} {name}@{digest}")


OLD_ADMINISTRATOR_PASSWORD = "old-administrator"
# The users `shop` and `library` of an old PostgreSQL. The passwords have what a shell or SQL could misread.
SHOP_PASSWORD = r"""it's "old" $HOME \n 50% #1"""
LIBRARY_PASSWORD = r"""$(date) 'n' `id`; -- "x\ y"""


class OldDatabase:
    """A PostgreSQL in a single container on the NAS, as an owner may have it for years."""

    def create(self) -> None:
        nas.succeed("docker load --quiet --input /etc/ugreen-csi/old-postgres.tar.gz")
        nas.succeed(
            "docker run --detach --name old-postgres --restart unless-stopped"
            f" --env POSTGRES_PASSWORD={OLD_ADMINISTRATOR_PASSWORD} --volume old-postgres:/var/lib/postgresql/data"
            # What the image has set by itself up to version 13. It lets in users with an old and with a new password.
            " --env POSTGRES_HOST_AUTH_METHOD=md5 postgres:17-alpine"
        )
        # While the image creates the database, it starts a server that does not listen here.
        nas.wait_until_succeeds(
            "docker exec old-postgres pg_isready --host=127.0.0.1", timeout=SOON
        )

        def literal(text: str) -> str:
            return "'" + text.replace("'", "''") + "'"

        self.sql(
            "postgres",
            f"""
            SET password_encryption = 'md5';
            CREATE ROLE shop LOGIN PASSWORD {literal(SHOP_PASSWORD)};
            SET password_encryption = 'scram-sha-256';
            CREATE ROLE library LOGIN PASSWORD {literal(LIBRARY_PASSWORD)};
            """,
        )
        self.sql("postgres", "CREATE DATABASE shop OWNER shop")
        self.sql("postgres", "CREATE DATABASE library OWNER library")
        self.sql(
            "shop",
            r"""
            CREATE EXTENSION citext;
            SET ROLE shop;
            CREATE TABLE entries (id bigserial PRIMARY KEY, name citext NOT NULL, note text);
            INSERT INTO entries (name, note)
              SELECT 'Entry ' || number, E'ä€😀 \' " \\ \\. \t \n $1 ' || md5(number::text)
              FROM generate_series(1, 5000) AS number;
            INSERT INTO entries (name, note) VALUES ('nothing', NULL), ('empty', '');
            """,
        )
        self.sql(
            "library",
            r'''
            SET ROLE library;
            CREATE SCHEMA "Old & new";
            CREATE TABLE "Old & new"."Reader's ""books""" (title text);
            INSERT INTO "Old & new"."Reader's ""books""" VALUES ('Größe'), ('100 % \N');
            ''',
        )

    def sql(self, database: str, statements: str) -> str:
        return nas.succeed(
            "docker exec --interactive old-postgres psql --username postgres --set ON_ERROR_STOP=on"
            f" --quiet --tuples-only --no-align --dbname {database} << 'END'\n{statements}\nEND"
        ).strip()

    def users(self) -> str:
        """All users with their rights and passwords."""
        return self.sql("postgres", "SELECT * FROM pg_authid ORDER BY rolname")

    def check_programs_can_log_in(self) -> None:
        """Logs in over the network, as the programs of both users do. Inside the container no password is needed."""
        for user, password in [("shop", SHOP_PASSWORD), ("library", LIBRARY_PASSWORD)]:
            login = (
                f'psql --host "$(hostname)" --username {user} --dbname {user}'
                " --tuples-only --no-align --command 'SELECT current_user'"
            )
            found = nas.succeed(
                f"docker exec --env PGPASSWORD={shlex.quote(password)} old-postgres sh -c {shlex.quote(login)} 2>&1"
            )
            t.assertEqual(found, f"{user}\n")


def prepare(guide: Guide) -> OldDatabase:
    """Starts the machines, up to what an owner has before the guide begins."""
    start_all()
    nas.wait_for_unit("docker.service")
    # The cluster starts meanwhile.
    old = OldDatabase()
    old.create()
    node1.wait_for_unit("k3s.service", timeout=START)
    for node in cluster_nodes():
        node1.wait_until_succeeds(f"kubectl get node {node.name}", timeout=START)
    kubectl("wait --for=condition=Ready node --all --timeout=300s", timeout=START)
    prepare_downloads()
    for unit in ["registry.service", "nginx.service"]:
        node1.wait_for_unit(unit)
    guide.provide_programs()
    for node in cluster_nodes():
        # So that the guide's `modprobe` has something to do.
        node.succeed("modprobe --remove nvme_tcp")
    return old


def new_sql(database: str, statements: str) -> str:
    """Asks the new database, as its administrator."""
    return node1.succeed(
        "kubectl --namespace postgres exec --stdin postgres-0 -- psql --username postgres --set ON_ERROR_STOP=on"
        f" --quiet --tuples-only --no-align --dbname {database} << 'END'\n{statements}\nEND"
    ).strip()


def content(sql: Callable[[str, str], str], databases: list[str]) -> dict[str, str]:
    """All that has to be the same after a move, by database."""
    questions = {
        "shop": """
            SELECT count(*), sum(id), md5(string_agg(entries::text, '|' ORDER BY id)) FROM entries;
            SELECT last_value, is_called FROM entries_id_seq;
            SELECT count(*) FROM entries WHERE name = 'ENTRY 7';
            SELECT tableowner FROM pg_tables WHERE tablename = 'entries';
            SELECT extname, nspname FROM pg_extension JOIN pg_namespace ON extnamespace = pg_namespace.oid ORDER BY 1;
            """,
        "library": '''
            SELECT title FROM "Old & new"."Reader's ""books""" ORDER BY title;
            SELECT tableowner FROM pg_tables WHERE schemaname = 'Old & new';
            ''',
    }
    return {database: sql(database, questions[database]) for database in databases}
