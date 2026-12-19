(function (wp) {
  var registerBlockType = wp.blocks.registerBlockType;
  var el = wp.element.createElement;
  var InspectorControls = wp.blockEditor.InspectorControls;
  var useBlockProps = wp.blockEditor.useBlockProps;
  var PanelBody = wp.components.PanelBody;
  var TextControl = wp.components.TextControl;
  var SelectControl = wp.components.SelectControl;

  var ASPECT_OPTIONS = [
    { label: "Hero Carousel (21:9)", value: "21:9" },
    { label: "Horizontal Strip (8:1)", value: "8:1" },
    { label: "Square / Product Tile (1:1)", value: "1:1" },
    { label: "Skyscraper (1:2)", value: "1:2" },
    { label: "Widescreen (16:9)", value: "16:9" }
  ];

  registerBlockType("merchant/banner", {
    title: "Merchant Banner",
    icon: "megaphone",
    category: "widgets",
    attributes: {
      slot: { type: "string", default: "banner-long" },
      aspect: { type: "string", default: "21:9" }
    },
    edit: function (props) {
      var attrs = props.attributes;
      var blockProps = useBlockProps({
        style: {
          border: "1px dashed #64748b",
          padding: "16px",
          borderRadius: "6px",
          textAlign: "center",
          background: "#f8fafc"
        }
      });

      return el(
        wp.element.Fragment,
        null,
        el(
          InspectorControls,
          null,
          el(
            PanelBody,
            { title: "Placement Settings", initialOpen: true },
            el(TextControl, {
              label: "Slot Name or Placement ID",
              help: "Matches data-sc-preset (e.g. banner-long) or numeric placement ID.",
              value: attrs.slot,
              onChange: function (value) {
                props.setAttributes({ slot: value });
              }
            }),
            el(SelectControl, {
              label: "Reserved Aspect Ratio (CLS 0.00)",
              value: attrs.aspect,
              options: ASPECT_OPTIONS,
              onChange: function (value) {
                props.setAttributes({ aspect: value });
              }
            })
          )
        ),
        el(
          "div",
          blockProps,
          el("strong", null, "Merchant Banner: "),
          el("code", null, attrs.slot || "(unset)"),
          el("span", { style: { marginLeft: "8px", color: "#475569" } }, "(" + (attrs.aspect || "21:9") + ")")
        )
      );
    },
    save: function () {
      return null;
    }
  });
})(window.wp);
