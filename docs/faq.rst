.. meta::
   :description: Platform support, offline builds and where to report failures.

.. _cim-faq:

Frequently asked questions
==========================

Do I have to change my project's build system?
----------------------------------------------

No. The generated Makefile can call a project's existing build
commands, including CMake, Ninja or another Makefile. You can
still build a component directly in its checkout. See :doc:`build`.

Where do I find the available targets?
--------------------------------------

Run ``cim list-targets`` for your configured sources. For the
`public examples <https://github.com/joabech/cim-manifests>`_,
follow :doc:`quickstart`. Use ``make sdk-help`` in a workspace
to see which phases that target supports.

Can I have two versions of an SDK on the same machine?
------------------------------------------------------

Yes. Run ``cim init`` twice with different ``--version`` and
``--workspace`` values. Each directory has its own checkouts.
The two workspaces can share a :ref:`mirror`.

Can I work offline?
-------------------

You can edit and build local checkouts if all required tools,
packages and sources are available. A mirror alone doesn't guarantee
an offline build. A recipe may fetch extra sources, and updates
may contact the remotes.

What should I save before deleting a workspace?
-----------------------------------------------

Push or back up local commits, untracked files and any edits to
the workspace manifests. Removing the directory removes those
copies. It leaves host packages and the shared mirror in place.
A workspace is a directory layout, not a sandbox.

Which platforms and toolchains can I use?
-----------------------------------------

The CLI runs on Linux, macOS and Windows. Each target has its own
host requirements. A manifest can select compiler archives by
host OS and CPU and run setup commands after extraction.
See :doc:`dependencies`.

Where should I report a failure?
--------------------------------

For an incorrect revision, package list or build recipe, contact
the target's manifest maintainer. For a CLI problem, open a
`cim issue <https://github.com/analogdevicesinc/cim/issues>`_
with the command, host OS and ``cim --version`` output. Remove
tokens and private URLs from logs before posting.
