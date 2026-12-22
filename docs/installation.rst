.. _cim-install:

Installation
============

Install Git, Make, tar and unzip. Targets that install Python packages
also need Python 3 with ``venv`` and pip. On Ubuntu:

.. code-block:: bash

   sudo apt install git make tar unzip curl python3 python3-pip python3-venv

Choose an installation method
-----------------------------

.. tab-set::

   .. tab-item:: Linux and macOS

      Download the installer and run it with ``sh``:

      .. code-block:: bash

         curl -fsSL https://analogdevicesinc.github.io/cim/install.sh -o install.sh
         sh install.sh

      The installer selects the latest release for your CPU and OS. On
      x86-64 Linux it distinguishes glibc from musl. The Arm64 Linux
      build requires glibc.

      On a new installation, the binary goes in ``~/.local/bin``. If the
      shell can't find it, add this line to your shell profile:

      .. code-block:: bash

         export PATH="$HOME/.local/bin:$PATH"

   .. tab-item:: Release archive

      Download a `release <https://github.com/analogdevicesinc/cim/releases>`_
      for your platform. Extract the archive and put the directory
      containing ``cim`` (Windows: ``cim.exe``) on your ``PATH``. Use this
      method for Windows or to select a specific version.

   .. tab-item:: From source

      Install `Rust <https://rust-lang.org/tools/install/>`_, then run:

      .. code-block:: bash

         git clone https://github.com/analogdevicesinc/cim.git
         cd cim
         cargo install --locked --path dsdk-cli

      To build without installing, run ``cargo build --release``. The
      executable is in ``target/release/``.

Open a new terminal and check which version runs:

.. code-block:: bash

   cim --version

.. collapsible:: Change the installation directory or reinstall

   The script updates an existing ``cim`` on ``PATH`` in place.
   ``CIM_BIN_DIR`` overrides that lookup. For a system-wide installation,
   review the downloaded script before running it with elevated privileges:

   .. code-block:: bash

      sudo CIM_BIN_DIR=/usr/local/bin sh install.sh

   Set ``CIM_FORCE=1`` to reinstall the same version. If you have more
   than one copy, run ``command -v cim`` to check which one runs first.

Updates
-------

On Linux and macOS, run ``cim utils update``. It checks GitHub Releases
and replaces the executable on your ``PATH`` if a newer version exists.
The previous binary stays beside it as ``cim.old``. You need write access
to that directory. On Windows, replace the binary from a new archive.

Shell completion
----------------

Add the line for your shell to its startup file. The shell reads the
completion script from the installed binary at startup.

.. tab-set::

   .. tab-item:: Bash

      In ``~/.bashrc`` (use a newer Bash than macOS's built-in 3.2):

      .. code-block:: bash

         eval "$(cim utils completion bash)"

   .. tab-item:: Zsh

      In ``~/.zshrc``, after ``compinit``:

      .. code-block:: bash

         source <(cim utils completion zsh)

   .. tab-item:: PowerShell

      In ``$PROFILE``:

      .. code-block:: powershell

         cim utils completion powershell | Out-String | Invoke-Expression

If completions still show old options, remove any startup line that
sources a previous ``cim.bash`` or ``completions/cim`` script.
