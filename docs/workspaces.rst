.. _cim-workspaces:

Workspaces and repositories
===========================

Run workspace commands from the directory containing ``.workspace``.
Before updating, check for changes in each checkout:

.. code-block:: bash

   cim foreach "git status --short --branch"
   cim update

``cim update`` uses the workspace manifest to update repositories. If
you change build instructions in ``sdk.yml``, regenerate the Makefile
with ``cim makefile``. To add a repository to the workspace manifest:

.. code-block:: bash

   cim add --name libiio --url https://github.com/analogdevicesinc/libiio.git --commit main

Select repositories
-------------------

Use ``--match`` to select repository names by regular expression. A
manifest author can also assign one or more groups to a repository:

.. code-block:: yaml

   gits:
     - name: docs-site
       url: https://example.org/docs-site.git
       commit: main
       group: [docs, optional]

Repositories without a group belong to ``default``. Group names are
comma-separated. A repository must pass both the group and name filters.

.. code-block:: bash

   cim init -t my-sdk --exclude-group docs,optional
   cd ~/dsdk-my-sdk
   cim foreach "git status" --match '^drivers/'
   cim update --include-group default,docs
   cim makefile

``init``, ``update``, ``foreach``, ``makefile`` and ``install pip``
accept ``--include-group`` and ``--exclude-group``. The last two reuse
the stored group selection when you omit both flags. This also keeps
installation steps for excluded repositories out of the Makefile.

A group filter retains repositories that supply :doc:`build fragments
<build>`. A name filter can still exclude them. To clear a stored
``--match`` selection, run ``cim update --all``.

.. _mirror:

Shared mirror
-------------

The mirror caches Git objects, toolchains and downloads across
workspaces. By default it lives at ``~/tmp/mirror``. Set ``mirror``
under ``[workspace]`` in :doc:`configuration` or pass ``--mirror PATH``
to override it for one invocation. Use ``--no-mirror`` when creating
an independent workspace.

.. warning::

   A clone made with Git's ``--reference`` can borrow objects from the
   mirror. Removing the mirror can break history, diffs and checkouts.
   A workspace created with ``--symlink`` can also depend on a shared
   toolchain or Python environment.

.. collapsible:: Check whether a checkout depends on the mirror

   In the checkout, inspect ``.git/objects/info/alternates``. If it
   points to the mirror, keep the mirror available while copying the
   borrowed objects into the clone with ``git repack -a``. Move the
   alternates file aside and run ``git fsck --full`` to verify the
   repository before deleting the file. Repeat for each checkout.

   If the mirror is already missing, restore it or run ``cim update``
   from the workspace with the original mirror path and access to the
   remotes. Check the repositories again before discarding any backups.

.. collapsible:: Collect documentation from the workspace

   .. code-block:: bash

      cim docs create
      cim docs build --format html
      cim docs serve --port 8000

   ``create`` collects repository docs. Use ``--symlink`` on Linux or
   macOS to edit the originals, or ``--force`` to recreate the tree.
   Use ``--theme`` to select an installed Sphinx theme. Other formats
   include ``pdf`` and ``epub``.

.. collapsible:: Generate a Dockerfile (experimental)

   .. code-block:: bash

      cim docker create -t optee-qemu-v8 -s https://github.com/joabech/cim-manifests
      docker build -t sdk-dev .
      docker run -it sdk-dev

   The Dockerfile downloads a release and initializes the workspace
   inside the image. Choose a base image with ``--distro`` (default:
   ``ubuntu:22.04``), a manifest revision with ``--version`` or a file
   name with ``--output``. Use ``--force`` to replace an existing file.
