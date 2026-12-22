.. meta::
   :description: Tag repositories and export a standalone manifest.

.. _cim-releases:

Releases and standalone manifests
==================================

Run release commands from an initialized workspace. Check the revisions
and local changes before exporting. A commit ID doesn't capture
uncommitted edits.

.. code-block:: bash

   cim foreach "git status --short --branch"
   cim release --tag v1.0.0 --dry-run

Tag repositories
----------------

Review the dry run, then omit ``--dry-run`` to tag repositories.
``--include`` and ``--exclude`` accept regular expressions, separated by
commas or supplied as repeated flags. Add ``--genconfig`` to write a
release manifest with pinned commits.

.. code-block:: bash

   cim release --tag v1.0.0 --exclude '^experimental-' --genconfig

.. warning::

   With ``--tag``, ``--force`` can replace existing tags, including
   remote tags. With ``--flatten`` it replaces the output directory.

Export a standalone target
--------------------------

Use ``--flatten`` to distribute a target without its base manifests.
Choose a new or empty output directory. You can export without tagging:

.. code-block:: bash

   cim release --flatten ../release-manifest
   cim list-targets --source ../release-manifest

``cim`` resolves the chain from the recorded manifest source or an
explicit ``--source``. It writes one ``sdk.yml`` without ``extends``
or ``overlay``, pins inherited and local repositories to their checked-out
commits, and copies local ``copy_files`` inputs from the levels that
declared them. Recipients still need access to the repositories and
downloads named in the result.

The exported ``.cim.yml`` exposes the target directly. To publish it in
a conventional manifest repository, copy the output into
``targets/<name>/`` without that index.

.. collapsible:: What happens to dependency files and build fragments?

   The export merges dependency files base first. It combines maps,
   deduplicates lists and uses the derived value for other conflicts.
   Variable references remain intact. YAML comments don't carry over.

   The export includes only the build fragments in use, including a
   shadowed fragment if the selected file includes it. It represents
   them as ``copy_files`` instead of publishing entire fragment
   repositories. The export fails if a required fragment is outside
   the workspace or depends on a file the export can't supply.

Check the output before distribution
------------------------------------

``cim`` reports remaining mentions of names removed by overlays.
Review those matches, starting with manifests and build rules. The
report can include false positives and doesn't flag inherited URLs,
paths or variables you kept.

To reject specific paths or text, put one regular expression per line
in a file outside the output directory. For example, ``release-deny.txt``
might contain:

.. code-block:: text

   git\.internal\.example\.org
   private-tools/

.. code-block:: bash

   cim release --flatten ../checked-manifest --deny ../release-deny.txt

A match in an output path or line stops the export before it writes
files. Lines beginning with ``#`` are comments. Review the result and
test it in a fresh workspace before publishing.
