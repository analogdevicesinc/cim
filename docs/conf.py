from docutils import nodes

project = "Code in Motion"
repository = "cim"
author = "Analog Devices, Inc."
copyright = "2026, Analog Devices, Inc."

extensions = ["adi_doctools"]
html_theme = "harmonic"
exclude_patterns = ["_build"]
html_static_path = ["sources"]
html_extra_path = ["install.sh"]
html_js_files = [("custom.umd.js", {"defer": "defer"})]
html_css_files = ["custom.min.css"]


def resolve_diagram_links(app, doctree, docname):
    # The svg directive embeds raw markup. Its directory links need file
    # names when building with Sphinx's plain HTML builder.
    if docname != "index" or app.builder.name != "html":
        return
    for node in doctree.findall(nodes.raw):
        svg = node.astext()
        if not svg.startswith("<svg "):
            continue
        for target in app.env.found_docs:
            uri = app.builder.get_relative_uri(docname, target)
            svg = svg.replace(f'href="{target}/', f'href="{uri}')
        node.replace_self(nodes.raw("", svg, format="html"))


def setup(app):
    app.connect("doctree-resolved", resolve_diagram_links)
