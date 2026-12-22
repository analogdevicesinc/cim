.. meta::
   :description: Define phases and build fragments for the generated Makefile.

.. _cim-build:

Makefiles and build phases
==========================

Run ``cim makefile`` in the workspace to generate a Makefile from
``sdk.yml``. Edit the manifest or a fragment rather than the generated
file. Use ``--no-dividers`` to omit section separators.

``make sdk-help`` lists available phases and installation targets.
The standard phases are ``envsetup``, ``build``, ``test``, ``clean``,
``flash`` and ``help``. Run one with ``make sdk-<phase>``. With no
argument, Make runs ``all``, which requests ``sdk-build`` and also
``sdk-test`` if the target defines test work. Use an explicit dependency
if tests must wait for the build when running in parallel.

Define a phase
--------------

Use a list of commands, a multiline string or a mapping with
``commands`` and ``depends_on``. This example delegates the build to
the project's own Makefile:

.. code-block:: yaml

   envsetup:
     - mkdir -p out
   build:
     depends_on: [sdk-envsetup]
     commands:
       - $(MAKE) -C firmware all
   test:
     depends_on: [sdk-build]
     commands: |
       $(MAKE) -C firmware check
   clean:
     - $(MAKE) -C firmware clean

Each recipe line runs in a separate shell. Use ``$(MAKE) -C directory``
or put ``cd directory && command`` on one line. For shell conditionals
and loops, use semicolons and trailing backslashes as in a Makefile.

Custom phases
-------------

Declare more names in ``phases``. For example, to run
``make sdk-lint``:

.. code-block:: yaml

   phases: [lint]
   lint:
     commands:
       - ruff check scripts

Use ``help:`` to replace the default help text. To keep the default
listing and add repository-specific help, define a ``<repository>-help``
target in a fragment.

Build fragments
---------------

For a repository named ``firmware``, put repository-specific rules in
``build/firmware.mk``. The following rule adds a prerequisite to
``sdk-lint`` when ``phases`` lists ``lint``:

.. code-block:: makefile

   firmware-lint: ; $(MAKE) -C firmware lint

``cim makefile`` discovers files named ``<repository>.mk`` and writes
``-include`` directives for them. The search order is:

#. If any repositories set ``fragments: true``, search only their
   checkouts in manifest order.
#. Otherwise, search ``build_folder``, which defaults to ``build/``.
   Use a single path or a list such as ``[build, board-build]``.

In either case, the last matching file wins **for each repository**.
See :doc:`overlays` to extend a base fragment instead of replacing it.

.. collapsible:: Include or exclude specific files

   Explicit entries come before discovered fragments. This example adds
   ``extra.mk`` and suppresses discovery for two repositories:

   .. code-block:: yaml

      makefile_include:
        files:
          - include extra.mk
        exclude: [qemu, trusted-services]

   Both keys are optional. A bare list of includes is also valid.
   The default goal stays ``all`` even if an included file declares a
   target first.

.. collapsible:: Diagnose a missing Make target

   Check the repository selection with ``cim foreach "git status -sb"``.
   Confirm that the selected fragment contains the expected
   ``<repository>-<phase>`` rule. Regenerate the Makefile after adding or
   renaming rules so ``cim`` can discover them. A warning about a missing
   prerequisite can also mean that an overlay removed its provider.
