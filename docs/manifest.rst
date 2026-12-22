.. _cim-manifest:

Write a manifest
================

A manifest source can be a local directory. Start with a target that
needs no network access or external repositories:

.. code-block:: bash

   mkdir -p local/targets/hello

Save the following as ``local/targets/hello/sdk.yml``:

.. code-block:: yaml

   build:
     - echo hello > greeting.txt
   test:
     - grep -qx hello greeting.txt

From the directory containing ``local/``, run:

.. code-block:: bash

   cim list-targets -s ./local
   cim init -s ./local -t hello -w "$PWD/hello" --no-mirror
   cd hello
   cim makefile
   make sdk-build
   make sdk-test

The build writes ``hello`` to ``greeting.txt``. The test passes only
if the file contains that line. Edit the file and rerun ``make sdk-test``
to see the failure. Run ``make sdk-build`` to restore it.

Target layout
-------------

By default, ``targets/<name>/sdk.yml`` defines a target named ``<name>``.
Put optional ``os-dependencies.yml`` and ``python-dependencies.yml``
beside it. See :doc:`dependencies` for their formats.

.. collapsible:: Use a different directory layout

   A ``.cim.yml`` file at the source root replaces the default search.
   Each matching directory containing ``sdk.yml`` supplies a target named
   after that directory. Explicit entries can also name individual files.

   .. code-block:: yaml

      members: ["boards/*", "tools/*"]
      targets:
        docs: guides/documentation/sdk.yml

   Duplicate names are errors. To use one file instead, pass
   ``-M`` or ``--manifest-path`` relative to the source root. This
   overrides the index and leaves ``--target`` to name the workspace.

   .. code-block:: bash

      cim init -s ./project -t demo -M boards/demo/sdk.yml

   To advertise versions in ``cim list-targets -t NAME``, name the
   source's branches or tags ``NAME-*``.

Repositories
------------

Add a ``gits`` list to check out code. Each ``name`` is a path inside
the workspace. Use a commit ID instead of a moving branch for a
reproducible checkout.

.. code-block:: yaml

   variables:
     BASE_URL: https://git.example.org/sdk

   gits:
     - name: platform
       url: ${{ BASE_URL }}/platform.git
       commit: main
       build:
         - $(MAKE) -C platform
     - name: platform/drivers
       url: ${{ BASE_URL }}/drivers.git
       commit: main
       git_depends_on: [platform]
       build_depends_on: [platform]

Here ``git_depends_on`` makes the parent checkout happen first.
``build_depends_on`` orders Make targets independently of the clone
order. It can also name a phase such as ``sdk-envsetup``. See
:doc:`workspaces` for group filters and :doc:`build` for recipes.

Variables
---------

Use ``${{ NAME }}`` in repository URLs, toolchain names, URLs and
destinations, and file sources and destinations. Variable values can
read host environment variables such as ``$HOST_ARCH``.

In recipes, ``cim`` translates ``${{ NAME }}`` to ``$(NAME)`` for
Make to expand. It writes manifest variables with ``?=``, so environment
or command-line values take precedence. For example:

.. code-block:: yaml

   variables:
     BOARD: demo
   build:
     - $(MAKE) -C firmware BOARD=${{ BOARD }}

Run ``make sdk-build BOARD=rev2`` to override the default for this build.
Make expressions such as ``$(CUSTOMER)`` pass through unchanged.

Files and downloads
-------------------

``copy_files`` takes local paths relative to the target directory,
directories, wildcards or URLs. A destination is relative to the
workspace. For example:

.. code-block:: yaml

   copy_files:
     - source: extra.mk
       dest: extra.mk
     - source: https://artifacts.example.org/sdk/tools.zip
       dest: downloads/tools.zip
       os: linux
       cache: true
       symlink: true

``cache`` keeps a copy in the mirror. With ``symlink`` the workspace
links to the cached file. Set ``os`` to ``linux``, ``darwin`` or
``windows`` to restrict an entry to one host OS.

.. collapsible:: Authenticate downloads

   Both ``toolchains`` and ``copy_files`` support request headers or
   HTTP Basic authentication. Store credentials in the environment,
   not in the manifest.

   .. code-block:: yaml

      copy_files:
        - source: https://artifacts.example.org/private/data.zip
          dest: data.zip
          headers:
            Authorization: "Bearer $API_TOKEN"

   For Basic authentication, replace ``headers`` with
   ``basic_auth: "user:$API_TOKEN"``. Unset variables in credentials
   cause an error before the request. Header names are case-insensitive.

.. collapsible:: Verify or refresh files

   Set ``sha256`` to the expected digest. Compare it with the publisher's
   checksum before accepting a new value. Preview changes with:

   .. code-block:: bash

      cim utils hash-copy-files --add-missing --dry-run
      cim utils hash-toolchains --add-missing --dry-run
      cim utils sync-copy-files --dry-run

   Remove ``--dry-run`` to apply the change. The toolchain command
   uses archives in the local mirror. The file hash command processes
   entries for all operating systems. Use ``sync-copy-files --force``
   to overwrite existing files.
