.. meta::
   :description: Host packages, Python environments, toolchains and project tools.

.. _cim-dependencies:

Dependencies and tools
======================

A target can install packages on the host, create Python environments,
download compilers and run project-specific install commands. Run the
following commands from the workspace. Skip sections your target
doesn't use.

Host packages
-------------

``cim install os-deps`` selects the package command and list for the
host from ``os-dependencies.yml``. On Linux, expect a request for
``sudo``. Use ``--no-sudo`` when already running with the necessary
permissions. ``--yes`` skips confirmation.

.. collapsible:: Example os-dependencies.yml

   A flat list works for one host. To share a list across architectures,
   use YAML anchors. ``cim`` flattens the lists and removes duplicates.

   .. code-block:: yaml

      common: &common [git, make, build-essential]
      multilib: &multilib [gcc-multilib, g++-multilib]

      linux-x86_64:
        ubuntu-22.04:
          command: apt-get install
          packages: [*common, *multilib]
      linux-aarch64:
        ubuntu-22.04:
          command: apt-get install
          packages: *common
      macos:
        macos-any:
          command: brew install
          packages: [git, cmake]

Python environments
-------------------

.. code-block:: bash

   cim install pip --list-profiles
   cim install pip --profile dev,docs

**Workspace packages** go into ``.venv``. Define profiles in
``python-dependencies.yml``. Without ``--profile``, ``cim`` selects the
profile named by ``default``.

.. code-block:: yaml

   profiles:
     docs:
       packages: [sphinx]
       requirements: [docs/requirements.txt]
     dev:
       packages: [pytest, ruff]
   default: docs

**Repository packages** go into ``.cim/<repository>/.venv``. Set
``python-deps`` on a ``gits`` entry in ``sdk.yml`` to one path or a list
of paths relative to that checkout. For example, a repository named
``firmware`` with ``python-deps: scripts/requirements.txt`` gets a
``$(FIRMWARE_VENV)`` variable in the generated Makefile. Group filters
apply to repository packages, not workspace profiles.

``cim`` uses `uv <https://docs.astral.sh/uv/>`_ with ``--refresh`` if
available, otherwise Python's ``venv`` and pip.

.. collapsible:: Repair a shared environment after upgrading Python

   With ``--symlink``, the workspace's ``.venv`` points to
   ``<mirror>/.venv``. Run ``cim install pip --repair`` from a workspace
   using that mirror. This checks the interpreter, tries to repair the
   link and ``pyvenv.cfg``, and restores pip. A healthy environment
   stays unchanged.

   If the repair fails, ``cim`` rebuilds the shared environment with
   only the current workspace's packages. Run ``cim install pip`` in
   the other workspaces to restore theirs. Avoid ``--force`` on a
   shared environment: it deletes the environment before reinstalling.
   Run ``--repair`` alone. It doesn't repair per-repository environments.

Toolchains
----------

``cim install toolchains`` downloads and extracts matching entries from
``sdk.yml``. The ``os`` and ``arch`` fields describe the **host**,
not the processor you're building for. Use ``--symlink`` to link to a
mirror installation or ``--force`` to replace an existing destination.

.. code-block:: yaml

   toolchains:
     - name: arm-tools.tar.xz
       url: https://artifacts.example.org/releases/
       destination: toolchains/arm
       strip_components: 1
       os: linux
       arch: x86_64
       environment:
         PATH: "$PWD/bin:$PATH"
       post_install_commands:
         - arm-none-eabi-gcc --version

Replace the example URL and archive name with your supplier's values.
Specify ``sha256`` to verify the archive. ``strip_components`` removes
leading directory levels. Post-install commands run in the destination
after extraction, not when reusing an existing link. ``$PWD`` refers to
the installation directory and ``$WORKSPACE`` to the workspace root.

Project tools
-------------

Define an ``install`` entry in ``sdk.yml`` for each tool. Run
``cim makefile`` after editing the manifest.

.. code-block:: yaml

   install:
     - name: generator
       os: linux
       depends_on_gits: [firmware]
       commands:
         - $(MAKE) -C firmware generator
       sentinel: true

.. code-block:: bash

   cim install tools --list
   cim install tools generator
   cim install tools --all

The named command runs ``make install-generator``. With ``sentinel: true``,
a successful install creates ``.cim/generator-installed`` so subsequent
runs skip the step. Use ``--force`` to repeat it. The generated Makefile
omits the step if the OS doesn't match or a required repository was
filtered out.
