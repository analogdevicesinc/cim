.. rst-class:: cim-home

Code in Motion
==============

.. only:: html

   .. container:: cim-intro

      Code in Motion (``cim``) sets up an SDK from a YAML manifest.
      It checks out each Git repository at the specified revision,
      installs the toolchains and generates a Makefile.

      :doc:`Install cim <installation>`
      `GitHub <https://github.com/analogdevicesinc/cim>`_

   .. container:: cim-terminal

      .. rubric:: CiM Demo

      | $ ``cim list-targets``
      | - no-OS
      | - optee-qemu-v8
      | - u-boot
      | …
      | $ ``cim init --install -t no-OS``
      | **✓ Workspace initialized**
      | $ ``cd ~/dsdk-no-OS``
      | $ ``make sdk-envsetup``
      | $ ``make sdk-build``

   .. rubric:: *Documentation* User guides
      :heading-level: 2

   .. grid::
      :columns: 4
      :class: cim-guides

      .. card:: Installation
         :ref: cim-install

         Install or update the CLI and set up shell completion.

      .. card:: First build
         :ref: cim-quickstart

         Build OP-TEE for QEMU or a no-OS project.

      .. card:: Workspaces
         :ref: cim-workspaces

         Select repositories, update checkouts and share a Git mirror.

      .. card:: Manifests
         :ref: cim-manifest

         Write a ``sdk.yml`` file and test it with a local build.

   .. toctree::
      :hidden:

      installation
      quickstart
      workspaces
      manifest

   .. _how-it-works:

   .. rubric:: *Workflow* From target to build
      :heading-level: 2

   .. container:: cim-workflow

      #. **Find a target**

         ``cim list-targets``

         Choose a board, emulator or SDK from a manifest repository.

      #. **Create a workspace**

         ``cim init -t <target>``

         Check out the revisions the target specifies.

      #. **Set up the build**

         ``cim makefile``

         Generate Make targets for the project's own build commands.

      #. **Build**

         ``make sdk-build``

         Compile the project. Run ``make sdk-test`` to test it.

   .. _state-diagram:

   .. rubric:: *Architecture* How the workspace fits together
      :heading-level: 2

   .. container:: cim-architecture

      .. svg:: images/architecture.svg

      Select a command or file in the diagram to open its documentation.
      The generated Makefile calls each project's own build tools, which
      you can also run directly in a checkout.

   .. _quickstart:

   .. rubric:: *Get started* Try a public target
      :heading-level: 2

   .. container::

      On Linux or macOS, download and run the installer. For Windows or
      a specific release, see :doc:`installation`.

      .. code-block:: bash

         curl -fsSL https://analogdevicesinc.github.io/cim/install.sh -o install.sh
         sh install.sh

      List the targets in the `public manifest repository
      <https://github.com/joabech/cim-manifests>`_:

      .. code-block:: bash

         cim list-targets --source https://github.com/joabech/cim-manifests

      Follow the :doc:`quick-start guide <quickstart>` to build no-OS or
      OP-TEE, or :doc:`try a local manifest <manifest>` without downloading
      an SDK.

   .. _faq:

   .. rubric:: *Reference* Commands and configuration
      :heading-level: 2

   .. toctree-preview::

      dependencies
      configuration
      build
      overlays
      releases
      faq
