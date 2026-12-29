package flash.text.engine {
    import __ruffle__.stub_constructor;

    import flash.display.DisplayObject;
    import flash.events.EventDispatcher;

    [API("662")]
    public final class GraphicElement extends ContentElement {
        public function GraphicElement(
            graphic:DisplayObject = null,
            elementWidth:Number = 15.0,
            elementHeight:Number = 15.0,
            elementFormat:ElementFormat = null,
            eventMirror:EventDispatcher = null,
            textRotation:String = "rotate0"
        ) {
            super(elementFormat, eventMirror, textRotation);

            stub_constructor("flash.text.engine.GraphicElement");

            this.init(graphic, elementWidth, elementHeight);
        }

        private native function init(graphic:DisplayObject, elementWidth:Number, elementHeight:Number):void;

        public native function get elementHeight():Number;
        public native function set elementHeight(value:Number):void;

        public native function get elementWidth():Number;
        public native function set elementWidth(value:Number):void;
        public native function get graphic():DisplayObject;
        public native function set graphic(value:DisplayObject):void;
    }
}
