.. meta::
   :description: User settings, manifest sources, credentials and network options.

.. _cim-configuration:

Configuration and access
========================

Run ``cim config --path`` to locate the user configuration. The usual
path is ``~/.config/cim/config.toml`` on Unix and macOS, or
``%LOCALAPPDATA%\cim\config.toml`` on Windows.

.. code-block:: bash

   cim config --template
   cim config --create
   cim config --edit
   cim config --validate

Use ``--list`` to inspect settings or ``--get KEY`` for a single value.
Keep each option under its TOML table. This example changes the workspace
prefix, adds a second source and skips tests during bootstrap:

.. code-block:: toml

   [workspace]
   workspace_prefix = "sdk-"
   mirror = "/data/sdk-mirror"

   [sources]
   default_source = "https://github.com/joabech/cim-manifests"

   [[sources.alternate_sources]]
   url = "$HOME/devel/local-manifests"

   [build]
   documentation_dirs = "wiki, manual, reference"

   [bootstrap]
   phases = ["envsetup", "build"]
   jobs = 8
   force = false
   symlink = false

By default, ``bootstrap`` runs ``envsetup``, ``build`` and ``test``,
using the number of logical CPUs for ``make -j``. Set ``phases = []``
to stop after setup. ``symlink`` shares toolchains and the workspace
Python environment through the :ref:`mirror`. Leave ``force`` off
unless you intend to replace existing workspace directories.

.. _sources:

Manifest sources
----------------

The default source is ``~/devel/cim-manifests``. If that path is absent,
``cim`` also checks the older ``~/devel/sdk-manager-manifests`` location.
``list-targets`` combines results from the default and alternate sources.
When initializing a workspace, the first source with the requested target
wins. Pass ``--source`` to select just one.

.. list-table::
   :header-rows: 1

   * - Source
     - Example
   * - HTTPS
     - ``https://github.com/org/manifests.git``
   * - SSH
     - ``git@github.com:org/manifests.git`` or ``ssh://git@host/org/manifests.git``
   * - Local Git repository
     - ``file:///srv/git/manifests.git`` or ``/srv/git/manifests.git``
   * - Working directory
     - ``~/devel/cim-manifests``

A working directory exposes uncommitted edits. With ``--version``,
``cim`` checks out a branch or tag in a temporary clone and reads only
committed files. Git URLs and bare repositories always use Git. The
workspace records the source so later commands such as ``release`` can
resolve files relative to the original target.

.. collapsible:: How does cim distinguish paths from SSH addresses?

   An existing path takes precedence. A colon before the first slash
   indicates an SCP-style address, except for a Windows drive letter.
   A local directory with ``HEAD`` and ``objects/`` but no ``targets/``
   counts as a bare repository.

Private repositories
--------------------

``cim`` runs the system Git client. Configure credentials before running
``cim``, then test access to both the manifest source and any private
repositories it lists.

.. code-block:: bash

   git ls-remote https://github.com/org/private-manifests.git
   cim list-targets --source https://github.com/org/private-manifests.git --verbose

.. tab-set::

   .. tab-item:: GitHub CLI

      Run ``gh auth login`` and ``gh auth setup-git``. For GitHub
      Enterprise Server, supply ``--hostname HOST`` to each command.
      Authorize the credential for the organization if it requires SSO.

   .. tab-item:: SSH

      Load the key into your agent and use an SSH source. To use SSH
      for HTTPS URLs in a specific organization, add this to
      ``~/.gitconfig``, replacing ``org`` with the organization name:

      .. code-block:: ini

         [url "git@github.com:org/"]
             insteadOf = https://github.com/org/

      Organizations that enforce SSO may require key authorization.

   .. tab-item:: CI

      Configure a noninteractive Git credential helper or deploy key.
      Grant read access to each required repository. A workflow token
      scoped to one repository may not cover the others. Keep secrets
      out of the manifest and command line.

Network settings
----------------

The default timeout for each Git subprocess is 1,800 seconds. For a
large checkout, increase it in ``config.toml``. The optional HTTP
low-speed limit needs both a rate in bytes per second and a duration:

.. code-block:: toml

   [network]
   git_timeout_secs = 3600
   low_speed_limit = 1000
   low_speed_time_secs = 30
   cert_validation = "strict"

Omit the two low-speed settings to disable that cutoff. Keep certificate
validation set to ``strict``. If your network uses an internal certificate
authority, install its CA certificate. ``relaxed`` disables verification
and ``auto`` can fall back to an unverified connection. Commands that
accept ``--cert-validation`` can override the setting for one run.
