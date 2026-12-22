.. _cim-quickstart:

Quick start
===========

:doc:`Install cim <installation>`, then choose a target. The two
examples use separate workspaces.

Build OP-TEE for QEMU
---------------------

This example uses a Linux host. The
`optee-qemu-v8 target <https://github.com/joabech/cim-manifests/tree/main/targets/optee-qemu-v8>`_
builds OP-TEE, Linux, QEMU and the boot firmware for an emulated Arm
system. You don't need a board.

Find a target
~~~~~~~~~~~~~

Use the public manifest repository explicitly. Without ``--source``,
``cim`` searches your :doc:`configured sources <configuration>`.

.. code-block:: bash

   manifests=https://github.com/joabech/cim-manifests
   cim list-targets --source "$manifests"
   cim list-targets --source "$manifests" --target optee-qemu-v8

The first command lists targets. The second lists the target's versions.
To select a branch or tag, pass ``--version`` to ``cim init``.

Create the workspace
~~~~~~~~~~~~~~~~~~~~

Choose a new directory. A workspace contains a copy of the manifest,
a ``.workspace`` file that records the source and selections, and a
checkout of each selected repository.

.. code-block:: bash

   cim init --source "$manifests" --target optee-qemu-v8 --workspace ~/optee
   cd ~/optee

Review ``sdk.yml`` and the dependency files before installing anything.
Manifest commands run with your permissions. Host packages affect the
whole machine.

Install dependencies
~~~~~~~~~~~~~~~~~~~~

.. code-block:: bash

   cim install os-deps
   cim install toolchains
   cim install pip
   cim makefile

The first command may ask for ``sudo``. The last generates the workspace
Makefile. For other targets, run ``cim install tools --list`` to check
for additional :doc:`installation steps <dependencies>`.

Build and test
~~~~~~~~~~~~~~

.. code-block:: bash

   make sdk-help
   make sdk-envsetup
   make sdk-build
   make sdk-test

For this target, ``sdk-envsetup`` links ``build/Makefile`` to
``qemu_v8.mk``. The build and test phases then run ``all`` and ``check``
in that directory. Run the Make targets again after editing the sources.
You don't need to initialize a new workspace for each build.

.. collapsible:: Set up a new workspace in one command

   Use ``cim init --full`` to install host packages, toolchains, Python
   dependencies and tools, and generate the Makefile. If the host
   packages are already present, use ``--install`` instead.

   .. code-block:: bash

      cim init -s "$manifests" -t optee-qemu-v8 --full
      cd ~/dsdk-optee-qemu-v8
      make sdk-envsetup
      make sdk-test

   Without ``--workspace``, the default path is ``~/dsdk-<target>``.

.. collapsible:: Run setup, build and test in CI

   On a host with the required system packages, use ``bootstrap`` in
   a fresh directory:

   .. code-block:: bash

      cim bootstrap -s "$manifests" -t optee-qemu-v8 -w "$PWD/optee-ci"

   This runs the equivalent of ``init --install``, then ``envsetup``,
   ``build`` and ``test`` in order. It stops at the first failed phase.
   It does **not** install host packages. Set the phases and number of
   jobs in :doc:`configuration`.

   In a terminal, omit ``--target`` to choose from a list. Without a
   terminal, supply the target explicitly. Pin ``--version`` if the
   job needs a specific manifest revision.

Build no-OS
-----------

On Linux or macOS, use the `no-OS target
<https://github.com/joabech/cim-manifests/tree/main/targets/no-OS>`_
from the public manifests. For a first build, ``--full`` installs
host packages as well as the SDK tools and may ask for ``sudo``.

.. code-block:: bash

   cim init -s https://github.com/joabech/cim-manifests -t no-OS --full
   cd ~/dsdk-no-OS
   make sdk-envsetup
   make sdk-build

If the host packages are already installed, use ``--install`` instead
of ``--full`` when creating a new workspace. You can omit ``-s`` if
you've :ref:`configured the source <sources>`.

To build another project in the same workspace, pass its name to Make:

.. code-block:: bash

   make sdk-build PROJ=adin1110
