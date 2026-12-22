.. meta::
   :description: Share one base manifest across related targets.

.. _cim-overlays:

Extend an existing target
=========================

Use ``extends`` when two targets share most of their manifests. Add new
entries in the normal sections of ``sdk.yml``. Change inherited entries
under ``overlay``. For example, this target adds a repository, replaces
a build command and removes a toolchain:

.. code-block:: yaml

   extends: example
   gits:
     - name: hello-world
       url: https://github.com/octocat/Hello-World.git
       commit: master
   overlay:
     gits:
       modify:
         - name: git-sandbox
           build:
             - echo "Building the derived target"
     toolchains:
       remove: [sh.rustup.rs]
     variables:
       set:
         GREETING: Hello

See the public `overlay-example
<https://github.com/joabech/cim-manifests/tree/main/targets/overlay-example>`_
for a complete target.

Select a base
-------------

``extends: example`` follows the base's default version. Pin a branch
or tag with ``extends: example@v2.0``. To use a different manifest
source, specify the fields separately:

.. code-block:: yaml

   extends:
     target: example
     version: v2.0
     source: https://github.com/org/manifests.git

``source`` accepts the same :ref:`sources` as ``--source``. Relative
paths start in the directory where you run ``cim``, not the directory
containing the manifest. Use an absolute path or URL for a shared base.

When changing a pin, :doc:`export <releases>` both versions to separate
directories and compare them with ``diff -r``. Check for new base
entries that have the same names or destinations as your additions.

Filter and modify entries
-------------------------

For ``gits``, ``toolchains``, ``install`` and ``copy_files``, the order
of operations is:

#. Apply ``remove`` or ``keep`` to the base.
#. Append the derived target's own entries. Names must be unique.
   For ``copy_files``, the key is ``dest``.
#. Apply ``modify`` to the combined list.

An unknown name is an error. To replace a whole entry, remove
it before adding another with the same key. Variables differ: the
derived value takes precedence.

.. collapsible:: Inherit only named entries

   Use ``keep`` instead of ``remove`` to exclude future additions to
   the base. This example keeps two repositories and no toolchains:

   .. code-block:: yaml

      extends: base-sdk
      overlay:
        gits:
          keep: [build, zephyr]
        toolchains:
          keep: []

   The same selection works for ``install``, ``copy_files`` and
   ``variables``. Use an explicit empty list to keep nothing. Don't
   combine ``keep`` and ``remove`` in one section. The filter doesn't
   affect new entries declared by the derived target.

   Removing an install step also removes inherited prerequisites
   referring to ``install-<name>``, unless the derived target replaces
   the step. Check the derived target's own prerequisites separately.

.. collapsible:: Filter host and Python dependencies

   Each level can supply its own dependency files. By default, the
   installer reads all levels. Filter inherited packages by name:

   .. code-block:: yaml

      overlay:
        python_dependencies:
          remove: [pyadi-iio]
        os_dependencies:
          keep: [git, make]

   Use the package name without a version, extras or markers. The
   filter applies to every inherited profile or distribution, not to
   the current level's files. You can therefore remove a package
   and specify another version in your own file.

Extend build commands
---------------------

A phase you omit stays unchanged. Defining it replaces both its commands
and prerequisites. To insert the base's list at a particular position,
use ``${{ INHERIT }}`` on its own line in each list you want to keep:

.. code-block:: yaml

   extends: example
   build:
     depends_on:
       - ${{ INHERIT }}
       - install-extra-tool
     commands:
       - echo "Starting build"
       - ${{ INHERIT }}
       - ./post-process.sh

In a chain, the placeholder represents the merged list from the level
below. A missing list contributes nothing. The placeholder also works
in custom phases and in ``makefile_include.files`` and
``makefile_include.exclude``. It cannot replace part of a command or
serve as a variable name.

.. note::

   For compatibility, ``envsetup`` and ``makefile_include`` without
   an explicit placeholder can still merge inherited items and emit
   a warning. Specify ``${{ INHERIT }}`` where you want to keep them.

.. collapsible:: Add a board-specific fragment

   Mark the base and derived fragment repositories with
   ``fragments: true``. The derived repository comes later, so its
   files take precedence. For a base using ``build_folder``, use
   ``overlay.gits.modify`` to mark its fragment repository too.
   Any marked repository disables the ``build_folder`` search.
   A derived ``build_folder`` replaces the entire base setting.

   .. code-block:: yaml

      extends: base-sdk
      gits:
        - name: board-build
          url: https://example.org/board-build.git
          commit: main
          fragments: true

   To keep the base's Zephyr rules and add one, put this in
   ``board-build/zephyr.mk``:

   .. code-block:: makefile

      include $(WORKSPACE)/build/zephyr.mk

      zephyr-flash: ; west flash -d $(WORKSPACE)/out/zephyr

   Without the include, only the replacement file supplies rules.
   Avoid defining the same recipe in both files.

Workspace files
---------------

``cim init`` keeps the requested target's files at the workspace root
and stores the originals from each ancestor under
``.cim/target-overlays/``, prefixed with the target name. For example,
the base manifest for ``extends: example`` is
``.cim/target-overlays/example-sdk.yml``. To distribute a single
manifest instead, see :doc:`releases`.
