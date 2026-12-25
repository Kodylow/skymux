"""Runs next to `pip install` and asks for what pip will ask for, but many things at the same time.

It runs in pip's own Python and uses pip's own code to read options, versions and conditions. It prints
one line, `ok` or why it can't help, and then goes on beside pip. It only fills the memory of the
SkyMux on this computer: what gets installed is up to pip alone, also when this guesses wrong.
"""

import sys

# Python would look for libraries in the folder it runs in first, and pip doesn't.
sys.path[:] = [folder for folder in sys.path if folder]

import hashlib
import json
import os
import re
import urllib.request
from concurrent.futures import FIRST_COMPLETED, ThreadPoolExecutor, wait
from email.parser import HeaderParser

PUBLIC = "https://pypi.org/simple"
FILES = "https://files.pythonhosted.org/"
PARALLEL = 32
MAX_PACKAGES = 2000
# A larger file waits until it is clear that no other version is needed.
SMALL = 1024 * 1024
MAX_AHEAD = 8 * 1024 * 1024


class CannotHelp(Exception):
    pass


def read_pip():
    """pip's own copies of the libraries that decide about versions."""
    global Requirement, InvalidRequirement, canonicalize_name, parse_wheel_filename
    global parse_sdist_filename, sys_tags, SpecifierSet, default_environment
    from pip._vendor.packaging.markers import default_environment
    from pip._vendor.packaging.requirements import InvalidRequirement, Requirement
    from pip._vendor.packaging.specifiers import SpecifierSet
    from pip._vendor.packaging.tags import sys_tags
    from pip._vendor.packaging.utils import (
        canonicalize_name,
        parse_sdist_filename,
        parse_wheel_filename,
    )


def read_options(arguments):
    import pip
    from pip._internal.cli.main_parser import parse_command
    from pip._internal.commands import create_command

    version = tuple(int(part) for part in re.findall(r"\d+", pip.__version__)[:2])
    if version < (22, 3):
        raise CannotHelp("it needs pip 22.3 or newer")
    other = [a for a in arguments if a.split("=")[0] == "--python"] or os.environ.get("PIP_PYTHON")
    if other:
        raise CannotHelp("pip installs for another Python")
    command, rest = parse_command(arguments)
    options, typed = create_command(command).parse_args(rest)
    options.keeps_installed = command == "install"
    if options.index_url.rstrip("/") != PUBLIC or options.extra_index_urls:
        raise CannotHelp("pip uses another package index")
    if options.no_index or options.find_links:
        raise CannotHelp("pip is told where to look for packages")
    unusual = ["platforms", "python_version", "implementation", "abis", "json_report_file", "proxy"]
    for name in unusual:
        if getattr(options, name, None):
            raise CannotHelp("pip has an option that it doesn't know: " + name)
    controls = options.format_control
    if controls.no_binary or controls.only_binary:
        raise CannotHelp("pip is told which kinds of files to use")
    return options, typed


def read_file(path, needs, limits, seen):
    """Reads a requirements file, and the ones it names."""
    if "://" in path:
        raise CannotHelp("a list of requirements comes from an address")
    path = os.path.abspath(path)
    if path in seen:
        return
    seen.add(path)
    with open(path, encoding="utf-8-sig") as file:
        text = file.read()
    for line in re.sub(r"\\\r?\n", "", text).splitlines():
        line = re.sub(r"(^|\s)#.*$", "", line).strip()
        if not line:
            continue
        if not line.startswith("-"):
            needs.append(re.split(r"\s--", line)[0])
            continue
        match = re.match(r"(-r|-c|--requirement|--constraint)[\s=]*(.+)$", line)
        if match:
            other = os.path.join(os.path.dirname(path), match.group(2).strip("'\""))
            into = needs if match.group(1) in ("-r", "--requirement") else limits
            read_file(other, into, limits, seen)
        elif re.match(r"(-e|--editable)[\s=]", line):
            needs.append(re.split(r"[\s=]+", line, maxsplit=1)[1])
        elif line.split("=")[0].strip() not in ("--require-hashes", "--prefer-binary"):
            raise CannotHelp("a list of requirements has its own options")


def read_project(folder, extras, needs):
    """What a project in a folder needs, as far as that is written down."""
    try:
        import tomllib as toml
    except ImportError:
        from pip._vendor import tomli as toml
    try:
        with open(os.path.join(folder, "pyproject.toml"), "rb") as file:
            project = toml.load(file)
    except OSError:
        return
    build = project.get("build-system", {}).get("requires", ["setuptools"])
    about = project.get("project", {})
    needs.extend(build)
    needs.extend(about.get("dependencies", []))
    for name, more in about.get("optional-dependencies", {}).items():
        if canonicalize_name(name) in extras:
            needs.extend(more)


def what_is_wanted(options, typed):
    needs, limits, seen = list(typed), [], set()
    for path in options.requirements:
        read_file(path, needs, limits, seen)
    for path in options.constraints:
        read_file(path, limits, limits, seen)
    needs.extend(getattr(options, "editables", None) or [])
    wanted, from_projects = [], []
    for text in needs:
        folder, _, extras = text.partition("[")
        if os.path.isdir(folder) and (os.sep in text or folder == "."):
            names = {canonicalize_name(e.strip()) for e in extras.rstrip("]").split(",")}
            read_project(folder, names, from_projects)
    for text in needs + from_projects:
        try:
            wanted.append(Requirement(text))
        except InvalidRequirement:
            pass  # A folder, a file or an address. pip knows.
    allowed = {}
    for text in limits:
        try:
            limit = Requirement(text)
        except InvalidRequirement:
            continue
        name = canonicalize_name(limit.name)
        allowed[name] = allowed.get(name, SpecifierSet()) & limit.specifier
    return [need for need in wanted if need.url is None], allowed


class Local:
    """The SkyMux on this computer."""

    def __init__(self, address, install):
        self.base = "http://%s/pypi/" % address
        self.install = install
        self.opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def ask(self, path, body=None):
        request = urllib.request.Request(self.base + path, data=body)
        request.add_header("x-skymux-run", "1")
        with self.opener.open(request, timeout=180) as answer:
            return answer.read()

    def files_of(self, name):
        return json.loads(self.ask("%s/simple/%s/" % (self.install, name)))["files"]

    def needs_of(self, path):
        text = self.ask("files/" + path + ".metadata").decode("utf-8", "replace")
        return HeaderParser().parsestr(text).get_all("Requires-Dist") or []


class Package:
    def __init__(self):
        self.limits = SpecifierSet()
        self.extras = set()
        self.releases = None  # Newest first, once they are known.
        self.chosen = None
        self.needs = {}  # Of each file that was looked at.


class Ahead:
    def __init__(self, local, options, allowed):
        self.local = local
        self.allowed = allowed
        self.pre = options.pre
        self.environment = default_environment()
        self.python = self.environment["python_full_version"]
        self.tags = {tag: i for i, tag in enumerate(sys_tags())}
        self.cache = options.cache_dir
        self.has_dependencies = not options.ignore_dependencies
        fresh = ["target_dir", "root_path", "prefix_path", "ignore_installed", "force_reinstall"]
        self.is_fresh = not options.keeps_installed or any(getattr(options, name, None) for name in fresh)
        self.is_upgrade = getattr(options, "upgrade", False)
        self.packages = {}
        self.sent = set()
        self.waiting = {}
        self.pool = ThreadPoolExecutor(PARALLEL)

    def later(self, take, call, *arguments):
        self.waiting[self.pool.submit(call, *arguments)] = take

    def installed(self, name):
        """What this Python has already. pip doesn't look further if that will do."""
        from importlib import metadata

        try:
            found = metadata.distribution(name)
            return found.version, found.requires or []
        except (metadata.PackageNotFoundError, ValueError):
            return None

    def add(self, need, extras_of_parent=(), is_typed=False):
        environments = [dict(self.environment, extra=e) for e in ("", *extras_of_parent)]
        if need.url or need.marker and not any(need.marker.evaluate(e) for e in environments):
            return
        name = canonicalize_name(need.name)
        package = self.packages.get(name)
        if package is None:
            if len(self.packages) == MAX_PACKAGES:
                return
            package = self.packages[name] = Package()
            package.limits = self.allowed.get(name, SpecifierSet())
            is_enough = not self.is_fresh and not (self.is_upgrade and is_typed)
            have = self.installed(name) if is_enough else None
            if have and (need.specifier & package.limits).contains(have[0], prereleases=True):
                package.releases = []
                package.extras |= {canonicalize_name(extra) for extra in need.extras}
                package.needs[None] = have[1]
                self.follow(package)
                return
            self.later(lambda files: self.list_is_here(package, files), self.local.files_of, name)
        extras = {canonicalize_name(extra) for extra in need.extras}
        limits = package.limits & need.specifier
        if limits != package.limits or not extras <= package.extras:
            package.limits = limits
            package.extras |= extras
            self.choose(package)

    def list_is_here(self, package, files):
        best = {}
        for file in files:
            requires = file.get("requires-python")
            try:
                if file.get("yanked") or requires and not SpecifierSet(requires).contains(self.python):
                    continue
                if file["filename"].endswith(".whl"):
                    _, version, build, tags = parse_wheel_filename(file["filename"])
                    ranks = [self.tags[tag] for tag in tags if tag in self.tags]
                    if not ranks:
                        continue
                    rank = (0, min(ranks), tuple(-part for part in build[:1]))
                else:
                    _, version = parse_sdist_filename(file["filename"])
                    rank = (1, 0, ())
            except Exception:
                continue  # pip leaves out what it can't read, too.
            if version not in best or rank < best[version][0]:
                best[version] = (rank, file)
        package.releases = sorted(((v, file) for v, (_, file) in best.items()), key=lambda r: r[0])
        package.releases.reverse()
        self.choose(package)

    def choose(self, package):
        if not package.releases:
            if package.releases is not None and None in package.needs:
                self.follow(package)
            return
        versions = [version for version, _ in package.releases]
        fitting = set(package.limits.filter(versions, prereleases=self.pre or None))
        file = next((file for version, file in package.releases if version in fitting), None)
        if file is None:
            return
        package.chosen = file
        if not self.has_dependencies:
            return
        path = file["url"].partition("/pypi/files/")[2]
        if path in package.needs:
            self.follow(package)
        elif file.get("core-metadata") or file.get("dist-info-metadata"):
            package.needs[path] = []

            def take(needs):
                package.needs[path] = needs
                if package.chosen is file:
                    self.follow(package)

            self.later(take, self.local.needs_of, path)

    def follow(self, package):
        """Looks at what the chosen release needs."""
        chosen = package.chosen
        path = chosen["url"].partition("/pypi/files/")[2] if chosen else None
        for text in package.needs.get(path, ()):
            try:
                need = Requirement(text)
            except InvalidRequirement:
                continue
            self.add(need, tuple(package.extras))

    def is_kept(self, path):
        """Whether pip has the file from an earlier install."""
        if not self.cache:
            return False
        name = hashlib.sha224((FILES + path).encode()).hexdigest()
        return any(
            os.path.exists(os.path.join(self.cache, folder, *name[:5], name))
            for folder in ("http-v2", "http")
        )

    def send_for_files(self, up_to):
        files, kept = [], []
        for package in self.packages.values():
            file = package.chosen
            size = file.get("size") if file else None
            path = file["url"].partition("/pypi/files/")[2] if file else ""
            if not path or path in self.sent or not size or size > up_to:
                continue
            self.sent.add(path)
            if self.is_kept(path):
                kept.append(path)
            else:
                files.append({"path": path, "size": size})
        if files or kept:
            body = json.dumps({"files": files, "kept": kept}).encode()
            self.later(lambda _: None, self.local.ask, "ahead", body)

    def run(self, wanted):
        for need in wanted:
            self.add(need, is_typed=True)
        is_settled = False
        while self.waiting:
            for done in wait(self.waiting, return_when=FIRST_COMPLETED).done:
                take = self.waiting.pop(done)
                try:
                    answer = done.result()
                except Exception:
                    continue  # pip asks again, and says what is wrong.
                take(answer)
            self.send_for_files(SMALL)
            if not self.waiting and not is_settled:
                is_settled = True
                self.send_for_files(MAX_AHEAD)


def main():
    address, install, arguments = sys.argv[1], sys.argv[2], sys.argv[3:]
    try:
        read_pip()
        options, typed = read_options(arguments)
        wanted, allowed = what_is_wanted(options, typed)
        if not wanted:
            raise CannotHelp("there is nothing to look up")
        local = Local(address, install)
        try:
            local.ask("ready")
        except OSError:
            raise CannotHelp("SkyMux has no server now, and this needs one") from None
        said = "ok"
    except CannotHelp as reason:
        said = str(reason)
    except (Exception, SystemExit) as error:
        said = "it can't read what pip was asked: %s" % type(error).__name__
    # From here on, nothing but pip writes to the terminal.
    print(said, flush=True)
    nowhere = os.open(os.devnull, os.O_RDWR)
    for stream in range(3):
        os.dup2(nowhere, stream)
    if said == "ok":
        Ahead(local, options, allowed).run(wanted)


main()
